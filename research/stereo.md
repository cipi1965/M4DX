# Stereo 3D in M4DX (`M4DX_STEREO`)

Status: step 1 (groundwork) merged (#273). Step 2 (`reproject`, with the shared UI cut) merged (#275). Step 3 (`sbs`, "real
3D") first version in review (branch `stereo-sbs`, #276): works on live HZD at 3840x1200 (section 4). Owner: M5 Max
session (took over from s2 on 2026-12-07; s2's branch `stereo-groundwork` is superseded by `stereo-1`). Decision record: Matteo approved stereo inside M4DX behind an
opt-in flag, off by default, separate PRs (Slack #m4dx, 2026-12-05 12:19). Gioele: two first-class modes, both optimized as far
as they go; the user picks one per device, there is no automatic default.

## Modes

| `M4DX_STEREO` | What renders | GPU cost | Image |
|---|---|---|---|
| unset / `0` | as today | none: no per-draw work, no pipeline or encoding change | mono |
| `reproject` | the game once, per-eye size | one native compose pass at output size (~1 ms est.) | two eyes from colour + scene depth |
| `sbs` | every camera pass again for the right eye, into per-eye twin textures (section 4) | 1.74x GPU on live HZD, shared passes (shadows) once | two real views |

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

Plan as written before step 2 (what was built is in "Step 2 delivered" below): native Metal compute + compose at present: scene colour + depth -> per-eye disparity (zero-parallax distance, pop-out knee as
in sfstereo) -> forward warp per eye, each eye shifted by half the disparity in opposite directions (halves the holes) ->
hole fill (sfstereo tex_fill=3 clone as the baseline, plus a background history reprojected over a few frames) -> UI layer
drawn flat on top in both eyes -> cursor. Later: a second depth layer (nearest + second-nearest surface from the depth pass)
for real background behind near objects; sfstereo's Hellblade layered test cut the smear 75-97 % in motion.

### Step 2 delivered: the UI cut and `M4DX_STEREO=reproject` (2026-12-07)

**UI cut (`src/unix/src/stereo_cut.rs`, shared with `sbs`).** Runs only with the SBS output on and `reproject` (sbs turns
it on when it ends its frames the same way). Every ExecuteCommandLists on the presenting queue is scanned (render passes
with their targets, depth and draw counts; RTV/DSV clears with the depth clear value; copy/resolve destinations; textures
made shader-readable), and at present the frame is analysed **by role, not by id**:
- depth `D` = the depth attachment of the last depth-tested pass before the UI (aspect within 2 % of the back buffer,
  at least half its width: render size, not window size);
- UI layer `U` = a target with alpha, cleared after a depth-tested pass, then drawn into (2+ draws, no render-size depth)
  before the first back-buffer pass; of several, the one drawn **last**;
- scene `S` = of the textures made readable for the pass that consumes `U`, the largest colour target written between the
  depth pass and the UI (ties: written last); fallback, the last colour target written before the UI;
- no UI layer but a back buffer written in two lists: the back buffer after its first list (sfstereo's `ui_snap_bind`), and
  the compose treats what differs from that snapshot as UI (sfstereo `hasScene=1`); no split at all: everything warped.
- Depth reversed or not: from `D`'s clear value this frame (HZD clears to 1.0: not reversed), `M4DX_STEREO_DEPTH_REVERSED`
  overrides.
Frame N's roles are frame N+1's plan: the scene is copied after the list that writes it for the k-th time (k from frame
N), the depth at the same point or, if frame N reused it before that, after the list with its m-th pass. The copy is a
command buffer of its own between two halves of the ExecuteCommandLists call, split at that list boundary (barrier on all
earlier queue work before the copy, and the next half's call barrier after). At present frame N+1 is analysed again and a
snapshot is used only if that frame's roles say it was taken at the right place, so a change of roles costs one frame of
2D, never a wrong image. The UI layer is not copied: it is sampled at present (checked unchanged since its last UI draw).

HZD (M5 Max; Beast-size virtual display 3840x1200, eye 1920x1200 at native render size; also the built-in panel, eye 864x1117,
render 1728x2234): every gameplay frame resolves to `layer`: scene 1920x1200 R10G10B10A2, depth
1920x1200 D32S8 cut `WithScene`, not reversed, UI 1920x1200 RGBA16F (t117), both snapshots confirmed (`m4dx: stereo cut`
log line). Correction to the step-1 reading of the trace (ids from a panel-run trace of this step, they differ per run): HZD draws its HUD **text** at eye size into an RGBA8 target
(t119, 7 one-draw passes, each read back by the next) and then the whole UI (bars, icons, compass and that text) into the
render-size RGBA16F layer (t117, 5 indexed draws); the composite reads `t114 t117 t115 t120 t121`. Picking the target with
most draws (sfstereo's rule) took the text-only layer, and bars/icons tore; "drawn last" picks t117 and the whole HUD is flat.
Menus and loading screens have no depth-tested pass: `none`, both eyes 2D.

**Compose (`src/unix/src/stereo_reproject.rs` + `.metal`).** In the present command buffer: two compute kernels at eye size
(temporal disparity from the depth snapshot, sampled with its own dimensions; per-eye background-side envelope), then one
full-screen draw over the two-eye drawable: per-eye march + bisection (each eye shifted by half the disparity, in opposite
directions), hole fill `tex_fill=3` (clone the background strip next to the silhouette), UI flat (where the UI layer's alpha
is above `M4DX_STEREO_UI_THRESH` the pixel is the game's final image at the same place in both eyes; a shifted sample that
would land on UI takes the scene snapshot instead, i.e. the background the UI hides), and the cursor. Ported from sfstereo's
`sfs_hlsl.h`/`sfs12.c` (Gioele's code, credited in the shader header). The final image is the game's own back buffer, so
colours and the game's UI composite are exact.

Disparity model and settings (sfstereo's tuned defaults): `M4DX_STEREO_ZPD` zero-parallax distance (400 cm),
`M4DX_STEREO_IPD` (63 mm) / `M4DX_STEREO_SCREEN_CM` (389 cm, virtual screen width) give the orthostereo maximum disparity
IPD/width = 0.0162 of the eye width (31 px at 1920: a point at infinity is one IPD apart on the virtual screen),
`M4DX_STEREO_DEPTH` scales it (percent), `M4DX_STEREO_MAX_DISP` sets it directly, `M4DX_STEREO_POPOUT` (0.35) and
`M4DX_STEREO_KNEE` (1, smooth roll-off; 0 = hard clamp) limit pop-out, `M4DX_STEREO_NEAR_CM` (10). Others:
`M4DX_STEREO_FILL` (3), `_ENVG` (16), `_EMA` (0.15), `_STEPS` (16), `_UI_THRESH` (2/255), `_SWAP`, `_CURSOR=0`,
`_DEBUG=1|5|8` (disparity / UI alpha / snapshots). Full list in the module doc of stereo_reproject.rs.

Convention (sfstereo's, verified): the left eye shows source `u + d/2`, the right eye `u - d/2`; `d > 0` behind the
zero-parallax plane. So far content sits further right in the right eye than in the left (uncrossed, behind the screen) and
near content further left in the right eye (crossed, in front: moved towards the centre of the SBS frame in both eyes).

Cursor: macOS draws the real cursor in one eye; the compose draws an arrow at the same eye position in the other eye (both
eyes when it can't tell). Position from `NSEvent.mouseLocation` and the Metal view's frame on screen (refreshed on the main
thread every 30 presents); hidden when the game hides the cursor (`CGCursorIsVisible`).

**Proof on live HZD** (M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3; virtual display "M4DX Beast SBS" 3840x1200@60,
picked by the PE hooks from its 3.2:1 aspect with no override, game set to Monitor 2 at 1920x1200 Borderless: log
`monitor 3840x1200 at 1728,0 looks 1920x1200 to the game`, back buffer and scene 1920x1200). Screenshots of that display only
(`screencapture -D 2`), kept outside git (b1_game, b1_curR, cb1_quest crop, r3_game on the panel, ur1/um1_hud with the Metal
HUD):
- gameplay (`b1_game.png`): per-block shift of the right eye vs the left (block matching on gradients, 120 px blocks):
  ground and Aloy in front of the 4 m plane -2..-8 px (crossed), distant background +18..+20 px (uncrossed), within the
  31 px maximum; the HUD blocks 0;
- HUD: on the bright HUD pixels of the quest text, health bar and compass, mean |left - right| = 0.00 (identical), the bow
  icon 0.13 overall; with the text-only layer (first attempt) the bars and icons tore;
- cursor (`b1_curR.png`, pause menu, cursor moved into the right eye): our arrow in the left eye at the same eye position
  as the system cursor in the right eye;
- built-in panel (`M4DX_STEREO_MIN_ASPECT10=0`, eye 864x1117, render 1728x2234 with the depth 2x the eye): same result
  (HUD identical, ground -2..-8, background +16..+18 screenshot px).

**Cost** (same session; HZD gameplay, still camera after Continue, M4DX_STATS windows over 30 s, ABBA):
Uncapped (game V-sync off, `M4DX_ALLOW_TEARING=1`, `M4DX_STATS_GPUFREQ=1`), 3840x1200 output, 1920x1200 per eye; pairs
whose median GPU clocks differ by more than 10 % are dropped (round 1: 1548 vs 1341 MHz):

| round | mono fps | reproject fps | GPU MHz (mono / rep.) | GPU busy ms/frame (mono / rep.) | present cb GPU ms (mono / rep.) | snapshot copies ms/frame |
|---|---|---|---|---|---|---|
| 2 | 123.0 | 119.0 | 1329 / 1269 | 5.87 / 6.54 | 0.043 / 0.361 | 0.058 |
| 3 | 140.9 | 138.0 | 1534 / 1475 | 5.52 / 5.88 | 0.040 / 0.323 | 0.059 |
| 4 | 130.5 | 114.2 | 1346 / 1360 | 5.87 / 6.15 | 0.043 / 0.346 | 0.062 |

V-sync on (as the game ships): 60.0 fps in both modes (2 rounds each), present cb 0.12 / 0.43-0.44 ms, snapshots
0.063 ms/frame. **Cost of `reproject`: ~0.35 ms of GPU per frame** at 3840x1200 on the M5 Max (compose +0.28-0.32 ms over
mono's two-eye present pass, snapshot copies of the 1920x1200 scene and depth +0.06 ms), measured directly per command
buffer (`stereo_present_gpu`, `stereo_snap_gpu`: new M4DX_STATS slots, GPU start-end of those command buffers). The frame's
GPU busy time moves by +0.3-0.7 ms (noise of a live scene). fps: -2..-12 % uncapped, but HZD here is not GPU bound (5.5-6.5 ms
of GPU at 114-141 fps), so the fps column is mostly CPU and pacing noise. Metal HUD (round 1, clocks not matched): mono
136.6 fps / GPU 6.95 ms, reproject 99.4 fps / GPU 7.90 ms.

**Flag off** (same machine, build 8699c07 on main 91ab1af): queue submit does one relaxed load (`stereo::hooked`, shared by
the trace and the cut, as before) and calls the unchanged submit path; the one-eye present is main's pass (moved into
`present_pass`, same encoding). vkd3d full run 562/599 (baseline `m166-off.csv` 561; the only differences are the known
flakes device_factory_create_device, root_signature_embedded, sdk_configuration_*), tools/run-tests.sh all PASS, hzd4 replay
images vs a main 91ab1af build: 60 frames, worst 0.0018 % of pixels changed (replay-to-replay noise).

Open: hole fill is sfstereo's single-layer clone (no background history or second depth layer yet); no motion test of
the fill's shimmer on M4DX; the cursor copy is a drawn arrow, not the system cursor's image; sbs needs `end_frame` at its
present before it turns the cut on; games whose UI is drawn into the back buffer inside one list fall back to warping the
whole image (no mid-list snapshot).

## 4. `sbs` (step 3)

Plan (before step 3): Metal vertex amplification (count 2, per-eye viewport, per-eye clip-space x shift), applied only to
scene draws before the UI cut, per-eye screen-space and temporal passes, shared work kept single.

### What was built instead, and why (branch `stereo-sbs`, src/unix/src/stereo_sbs.rs)

**Amplification (option a) doesn't fit MSC 4.0b3.** The per-eye shift needs `[[amplification_id]]` in the vertex
function. MSC has no option for it (its API and the 4.0b3 headers have none; `dx.op.viewID` is rejected), its vertex entry
points have a fixed signature, and the separate stage-in function is a linked visible function, which can't take an
entry-point attribute either. Without the id both amplified views get the same position (no parallax). And amplification
only renders the *geometry* passes into two slices: every later full-screen, compute and temporal pass would have to read
the slice of its own eye, i.e. every Texture2D SRV/UAV read of an eye-dependent texture in every later PS/CS rewritten to
an array access with a per-eye slice, with the descriptor's texture type changed at run time. Which textures are
eye-dependent is only known from descriptor contents at draw time, so the shaders can't be rewritten ahead of time.

**RT layout: separate per-eye resources** (the 3D Vision "automatic" approach). A double-width target breaks every
UV-sampled post pass (UVs from 0 to 1 cover both eyes, compute dispatches are sized for one eye); a 2-slice array has the
per-eye sampling problem above. Separate per-eye textures need no shader change at all for the passes after the geometry:
the right eye's passes simply see the right eye's textures through its own descriptors.

**How (option b, at pass granularity):**
- The left eye is the game's frame, untouched (byte-identical to mono). Every ExecuteCommandLists gets a right-eye copy of its
  lists, appended after them (`extend`, called at the top of `Queue::submit_now`, one relaxed load when off).
- **Twins**: every camera-sized texture gets a private twin of the same shape, made on first use by a right-eye list:
  2D, private, at least 32x32, a render target or UAV (or the destination of a copy/resolve from a twin), with a camera
  aspect. Camera aspects: the back buffer (the eye) and the depth target of every render pass with >= 64 draws that isn't
  square (shadow maps are): HZD letterboxes a 16:10 render (1280x800 in hzd4) into a 1728x1117 window, so the eye's aspect
  alone misses it. `M4DX_STEREO_CAMERA=WxH` adds one by hand. Texture views of twinned textures get twin views.
- **Right-eye stream** (`right_stream`): render-target/depth attachments, clears, copies, resolves, barriers and discards
  name the twins; the descriptor heap (SetDescriptorHeaps) and descriptor tables (SetGraphics/ComputeRootDescriptorTable)
  point into a twin heap; queries and texture-to-buffer copies are dropped. Render passes that write no twin (shadow
  cascades and other non-camera targets) are dropped too: their output is the same for both eyes. Dispatches all run again
  (they may write twins through descriptors). A list that names no twin at all is dropped entirely.
- **Twin descriptor heaps**: before the right-eye lists of a call, one compute dispatch per shader-visible heap they use
  copies the heap (HZD: 2 heaps of 524,288 descriptors, 12 MB each) into its twin and replaces every texture or view
  resource ID of a twinned texture by its twin's (binary search in a sorted table). The PE side writes descriptors with
  memcpy, so there is no cheaper point to learn them.
- **Shift**: passes with a twinned depth target draw with a pipeline variant whose vertex shader goes through a new DXIL
  rewrite, `STEREO_SHIFT` (tools/dxilconv, m4dx_rewrite.cpp `stereoShift`): `x += w * K * clamp(1 - zpd / w, -pop, 1)`, 0 where
  w == 1 (full-screen and 2D draws) or w <= 0. That is sfstereo's disparity model on the vertex's view depth w:
  K = 2 * max_disp in NDC (max_disp 0.0162 of the eye width = orthostereo at 60.7 mm IPD), zpd 4 (view units; HZD: metres),
  pop-out clamp 0.35 (`M4DX_STEREO_MAX_DISP`, `_ZPD`, `_POP`, `_KNEE`). Passes without a camera depth target (UI layer,
  composites, post) keep the original pipelines, so the UI is drawn flat and identical in both eyes. Variants are compiled
  on 4 background threads (`M4DX_STEREO_THREADS`) on first use; until one is ready its draws are unshifted.
  `M4DX_STEREO_SYNC=1` compiles them at once (replays). GS/tessellation/stream-output pipelines get no variant yet.
- **Present**: the right half shows the back buffer's twin.
- **Asymmetric eyes**: the left eye is the game's camera, the right eye is offset by the whole disparity. That keeps
  the left eye equal to mono (a free correctness check) and needs one variant per pipeline instead of two.
- Replay: `m4dx-replay` with `M4DX_STEREO=sbs` makes the stereo-output call that captures don't record, and writes
  `frame_NNN_r.png` for the right eye.

### Pass classification (HZD, from the right-eye streams)

`M4DX_STEREO_PASSES=2400` on live HZD (gameplay frame 2400, eye 1920x1200, render 1920x1200; full list in the run's
`passes.txt`): 81 lists per frame, of which 25 also run for the right eye and 31 don't (no twin named: shadow and other
non-camera work, compute lists). Per frame:

| | count | what |
|---|---|---|
| render passes twice, right eye shifted | 23 | depth prepass, G-buffer MRT `[1920x1200 f29 f10 f35 f10 f28] depth f19`, the forward/transparent passes on the scene depth, half-res (960x600 depth f39) and quarter-res passes with their own depth |
| render passes twice, flat (no camera depth) | 95 | lighting, post chain (half, quarter, 1/8, 1/16 res; bloom down to 60x37), tonemap `[1920x1200 f24]`, UI layer, final composite, the back buffer |
| render passes once (shared target) | 27 | shadow cascades `depth 2048x2048 f39` (12) and `1024x1024 f39` (4), 256x256 probe/sky passes, 64x64 / 16x16 / 30x18 targets |
| dispatches again (right eye) | 55 | compute in lists that touch camera targets |
| dispatches once | 84 | compute in lists without twins |

So the shared work the design wanted single (shadow maps, non-camera compute) stays single, temporal passes (TAA, motion
blur, exposure) keep one history per eye through the twins, and full-screen passes run per eye on per-eye inputs.

### Results

All on M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3.

**Live HZD on the virtual Beast display** ("M4DX Beast SBS (virtual 3840x1200)", 3840x1200@60, no
`M4DX_STEREO_MIN_ASPECT10` needed): `M4DX_STEREO=sbs M4DX_STEREO_MONITOR_X=1728`, HZD settings Monitor 2, 1920x1200,
Borderless, TAA, motion blur on (tools/hzd-settings otherwise). Log: `PE side: monitor 3840x1200 at 1728,0 looks 1920x1200
to the game`; the game window is 3840x1200 at 1728,0, the game renders 1920x1200, each eye is 1920x1200.
- Two real views: disparity measured by block matching between the halves of a gameplay screenshot (right eye minus
  left): Aloy (~2 m) -11 px (in front of the screen plane), ground at ~4 m 0 px, far stairs/rocks +27 px (the limit at
  infinity is 0.0162 x 1920 = 31 px), HUD text and icons 0 px (flat, the same in both eyes). No disocclusion haze: the
  right eye is rendered, so what the left eye can't see is really there. Walking (W held): both eyes stay consistent, no
  visible TAA ghosting or eye mixing in the screenshots.
- GPU busy per presented frame (M4DX_STATS, gameplay, 2 s windows, vsync on, both at ~60 fps): **mono 6.04 ms, sbs
  10.56 / 10.45 ms (two runs): 1.74x**, GPU clock ~1550 MHz in both. 375 MB of twin textures.
- After the rebase on main 96e8c4f (with #275): sbs again 10.36 ms/frame, Aloy -11 px, far field +27 px, HUD 0 px;
  `reproject` on the same display and build 6.02 ms/frame (its compose included), both eyes shown, HUD flat.
- Right-eye pipeline variants compile in the background in the first seconds of gameplay (draws without a ready variant
  are drawn unshifted meanwhile; one 2 s window of the second run had 87 presents).

**hzd4 replay** (`M4DX_STEREO=sbs M4DX_STEREO_SYNC=1`, 1728x1117 eye, 1280x800 render): right-eye frames show parallax
(frame 30: Aloy -10 px, stairs +13 px, HUD 0 px). GPU busy per frame, median of frames 6-59, ABBA x4, --no-images:
mono 4.89-4.93 ms, sbs 8.78-8.83 ms (**1.79x**; round 1 discarded as warm-up; the mono arms ran ~15 % lower clock, so
the ratio at equal clock is a little lower). Left eye vs mono images: worst frame 0.014 % of pixels changed (shared
buffers such as culling results are written by the right eye last, see below).

**Flag off** (`M4DX_STEREO` unset): hzd4 replay images vs main a9e74b2: worst frame 0.003 % changed (replay noise);
full vkd3d-proton run (m4dx-test-a2, -j 6): 562 pass / 599 vs 561 for pm/m166-off.csv; the only differences are the known
flakes (root_signature_embedded, sdk_configuration_creation/_set_sdk_path, sdk_configuration1); tools/run-tests.sh all
pass. Again after the rebase on 96e8c4f: hzd4 images vs main 96e8c4f worst 0.0031 %, vkd3d 561 / 599 (differences:
device_factory, root_signature_embedded, sdk_configuration_set_sdk_path, all known flakes), run-tests all pass. With the flag off nothing new runs per draw: per ExecuteCommandLists one more relaxed load (`stereo_sbs::active`),
per resource/view/pipeline creation and handle release one cached mode check; shader-cache keys and pipelines unchanged.

Proof screenshots (kept out of git, in the worktree's `scratch/`): live sbs still and walking at 3840x1200, live mono
still, a second live sbs run, hzd4 replay frame 30 left and right eye.

### Velocity: the previous-frame clip position gets the shift too (#302)

The twins give each eye its own TAA history and velocity target, but `STEREO_SHIFT` shifted only SV_Position. Engines with
TAA or motion blur also pass the previous frame's clip position as an interpolant (a second mul() chain with last frame's
matrices) and the pixel shader writes velocity = current - previous. Unshifted, the right eye's eye shift reads as motion
of `w·K·clamp(1 − zpd/w)`: motion blur smears along it (worse with disparity) and TAA reprojects history off by it.

`rw::STEREO_PREV` (m4dx_rewrite.cpp `stereoShift`, on with sbs; `M4DX_STEREO_PREV_SHIFT=0` turns it off, which gives the
shaders of before byte for byte) shifts every other **clip position** the shader outputs, each with its own w (same
formula, same w == 1 and w <= 0 rules). A clip position is a float4 user output (not a system value), each column stored
once, w not a constant, whose x and w
- read the rows of **one matrix product**: walking back through float arithmetic (fadd/fmul/fmad/dot, phi, select) to
  cbufferLoadLegacy, x and w read the same rows (matrix stored one row per register: mul(v, M) row_major, mul(M, v)
  column_major; at least 3 rows), or the same rows except one register each, w's 3 after x's (mul(M, v) row_major,
  mul(v, M) column_major). Rows indexed per instance (base + k) count as rows; a single dynamically indexed row (colour
  curves, palettes) doesn't;
- read only constant buffers that SV_Position's x and w read too (the camera's: the previous view-projection sits next
  to the current one; a light matrix in a buffer of its own is not taken).
That leaves alone world/view positions with w == 1 (w constant, or exactly 1 at run time: d = 0), packed interpolants
(a normal with a world coordinate in w: x and w read different rows), light-space positions from another buffer, and
curve lookups. A copy of the current clip position is shifted too (right for velocity and for screen-space UVs). Not
covered: a previous view-projection in a constant buffer SV_Position doesn't read (left alone, as before), and a
perspective light matrix in the camera's buffer (would be shifted; none in HZD). Each right-eye variant logs its choice:
`m4dx: shader <hash>: stereo prev: o1 STAGE_IO1` (or `no previous-position output`).

HZD (hzd4, 107 right-eye vertex shaders): 60 get a previous position shifted (57 `STAGE_IO1`, 3 `STAGE_IO0`); in all of
them its x/w read rows 8-11 of the camera buffer (or instance base + 8..11), next to SV_Position's rows 0-3. The 47 others
output no previous position (depth/shadow-like passes, static geometry, UI); the float4 outputs the rule rejected in them are
(packed normal + world coordinate, fog/colour, curve lookups). Unit tests: `dxilconv::tests::stereo_prev_*` (run with a
dxilconv that has the pass, e.g. `M4DX_DXILCONV_PATH`; skipped otherwise).

Result, hzd4 replay (`M4DX_STEREO=sbs M4DX_STEREO_SYNC=1`, eye 1728x1117, frames 40-59, tools/stereo/sharpness.py: right ÷
left horizontal gradient energy, blocks matched by disparity; M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3; the
capture has HZD's default motion blur + TAA):

| disparity | < 5 px | 5–12 | 12–20 | 20–26 |
|---|---|---|---|---|
| before (`M4DX_STEREO_PREV_SHIFT=0`, same as main) | 0.99 | 0.53 | 0.58 | 0.63 |
| after | 1.00 | 0.99 | 0.85 | 0.77 |

(26+ px: under 120 blocks, not meaningful.) Some loss remains at large disparity; likely candidates are effects whose
velocity doesn't come from these vertex outputs (to check live on the M2 Pro with motion blur off/on). The left eye moves
by ±1-2 levels over many pixels (mean 0.15-0.5 of 255): shared non-twinned buffers (exposure and similar, "Buffers are
shared between the eyes" below) now see a sharper right eye.

### Open issues (sbs)
- **Buffers are shared between the eyes.** Only textures have twins. Compute that writes buffers (GPU culling, light
  lists, histograms, particles) runs again for the right eye and overwrites the left eye's results, so later left-eye
  work of the same frame reads right-eye data (a few-pixel shift in tiled data; GPU particles may simulate twice per
  frame). Fix: twin the buffers that camera compute writes (needs the UAV bindings of each dispatch, uavres.rs).
- **The twin descriptor heaps are rewritten before every call with right-eye lists** (one dispatch per heap, 12 MB
  each): part of the 1.74x. Skipping unchanged heaps needs a dirty signal from the PE side.
- **Compute queue**: the twin heap is shared by all queues; a remap on one queue can overlap right-eye work on another
  (it writes the same values unless descriptors changed in between).
- **Asymmetric eyes**: the left eye is the game's camera, the right eye carries the whole disparity. A symmetric split
  (half each) needs a variant per eye.
- **Full-screen sky/fog at infinity** drawn with w == 1 gets no disparity (it sits at the screen plane, behind which far
  geometry has +31 px); not visible in the HZD frames checked, but expected in open sky scenes.
- No variant (no parallax) for GS/tessellation/stream-output pipelines.
- **UI decision**: sbs keeps the UI flat with its own rule (no camera depth target, no shift), not with `stereo_cut.rs`'s
  roles. Using the cut would mean turning it on for sbs (`set_queue`, `end_frame` at the sbs present), which also takes
  the scene/depth snapshots reproject needs and sbs doesn't. Follow-up: a roles-only mode of the cut, then shift only the
  passes before `ui_first`, for games whose UI pass binds the scene depth.
- Cursor: macOS draws the system cursor in one eye; the present draws the same arrow in the other eye
  (`stereo_sbs::draw_cursor`, the arrow and `stereo_reproject::cursor` of the reproject compose; `M4DX_STEREO_CURSOR=0`
  turns it off).

**dxilconv for sbs.** The shift needs the `STEREO_SHIFT` rewrite in this branch's tools/dxilconv patch. Build it into
directories of your own (never into the shared ~/Developer/toolchains/dxilconv-x86_64 or the shared DXC checkout, which
build.sh would patch in place):
`DXC=<own DirectXShaderCompiler clone at 4488d1ca> DXC_BUILD=<own build dir> DXILCONV_OUT=<own dir> DXCOMPILER_OUT=<own dir> tools/dxilconv/build.sh`
(an APFS clone, `cp -c -R`, of an existing source and build tree makes it a 30 s incremental build), then run with
`M4DX_DXILCONV_PATH=<own dir>`. With a dxilconv without the rewrite, sbs still runs both eyes, without parallax: each
variant fails once with "this dxilconv has no STEREO_SHIFT rewrite" (logged once) and its draws use the original pipeline.

## Open questions for steps 2 and 3

Found while doing step 1 or raised in the review of s2's branch (M2 Pro supervisor, 2026-12-07):
- **Pass classification**: deciding automatically which passes are "scene", "UI" and "final" (HZD: by the trace above;
  in general: the last depth-tested pass, the UI target that is cleared and drawn after it, the passes sampling both).
  Per game hints vs heuristics; what to do when the frame has no clean cut (UI drawn straight into the scene target).
- **Render-target layout for two eyes** (decided for sbs: per-eye twin textures, section 4; was undecided): two textures per eye-dependent target, a 2-slice array (needed by
  vertex amplification with render-target-array-index), or one double-width texture with two viewports. Affects every
  screen-space pass, the copies and the descriptors the game writes.
- **sbs and `SV_ViewID`** (answered in section 4: the shift is injected by the DXIL rewrite, per-eye passes instead of amplification): MSC 4.0b3 rejects `dx.op.viewID`, so a per-eye clip-space shift can't come from the shader the
  game wrote. Options: inject it in our DXIL rewrite (the vertex shader's position output gets `x += eye * shift * w`), or a
  draw-twice fallback with a per-eye root constant/viewport. Which draws get it (scene only, before the cut).
- **Depth for reproject** (sfstereo caveats): copy the depth after its clear and after the last scene pass, not at present
  (HZD reuses it); HZD's depth is not reversed-Z (near = 0); the render size is not the window size (1728x2234 here for an
  864x1117 eye, 1905x1237 for 1814x1178 on the M2 Pro, FSR sizes below the eye), so the depth is sampled with its own
  dimensions; R32G8X24 needs a depth-only view.
- **Temporal passes in sbs** (sbs: one history per eye through the twins): TAA, motion blur, exposure: one history per eye, or shared (eye 2 reprojected).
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
