<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Present pacing: uncommitted layer properties (no), presents that are never shown (yes) (2026-12-07)

Question (from #251, research/arm64.md, "side observation"): on the default (CrossOver `macdrv_functions`) path
D3D12HelloTriangle (`Present(1, 0)`) was counted at ~1,800 presents/s in a visible window, on the AppKit path
(`M4DX_MACVIEW=appkit`, which flushes `CATransaction` after setting the layer up) at the display rate. The
hypothesis: the swapchain sets its CAMetalLayer's properties (`displaySyncEnabled`, `maximumDrawableCount`,
`drawableSize`, `pixelFormat`, `framebufferOnly`, `device`) on the app's Wine thread, which has no run loop,
so the implicit Core Animation transaction is never committed and the layer runs with defaults or stale values
(V-sync off, wrong drawable count or size).

**Result: the hypothesis is wrong. Both paths behave the same, with or without a flush. The ~1,800/s is a
different effect: presents the window server never shows (`presentedTime` 0) whose drawables come back at once,
so nothing holds the app to the display. It shows up on both paths, depending on the state of the display and
window at the time.** The fix is a pacer that holds SyncInterval n ≥ 1 presents to refresh / n (on by default,
`M4DX_PRESENT_PACE=0` off). It does nothing while the frames are shown (presentbench ABBA: frame times
unchanged). The flush became an opt-in knob (`M4DX_LAYER_COMMIT=1`) because it changes nothing measurable.

All numbers: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**, built-in 120 Hz panel (the only active
display; `CGDisplayModeGetRefreshRate` 120). The session's screen was in use remotely, so "visible" windows were
often not actually shown (see §2). This is the condition that exposed the problem.

## 1. Where the layer is set up, from which thread

- `Swapchain::create` (swapchain.rs, app thread, i.e. a Wine thread with no run loop): `setDevice`,
  `setPixelFormat`, `setFramebufferOnly(true)`, `setDrawableSize(w, h)`, `setMaximumDrawableCount(3)`,
  `setDisplaySyncEnabled(true)`. Then `MetalView::layer_configured()`, which flushes only on the AppKit path
  (#251: there the layer itself is created on the Wine thread and stays blank without the flush). On the
  macdrv path winemac creates the `WineMetalView` and its layer on the main thread.
- `present_now` (app thread, or the queue thread with `M4DX_PRESENT_ASYNC=1`): `setDisplaySyncEnabled` only
  when it changes. The layer stays display-synced unless `M4DX_ALLOW_TEARING=1`, where SyncInterval 0 turns it
  off. dxgi doesn't pass the Present flags to the unix side, and `CheckFeatureSupport` reports
  `DXGI_FEATURE_PRESENT_ALLOW_TEARING` = FALSE, so apps never pass `DXGI_PRESENT_ALLOW_TEARING`.
- `Swapchain::resize` (ResizeBuffers, app thread, queue drained): `setPixelFormat` if the format changed, then
  `setDrawableSize(w, h)` with the new back buffer size (0 already resolved to the client size on the PE
  side). The present pass samples the back buffer into the drawable with a full-screen triangle, so a drawable
  of the right size is all that matters.

DXMT, for comparison (src/winemetal/unix/winemetal_unix.c, `_MetalLayer_setProps`): it sets the same properties
inside `dispatch_sync` to the main queue, and `display_sync_enabled = false` always.

## 2. Measurements

`M4DX_PRESENT_TRACE=1` (new, pacing.rs): a presented handler on every drawable records `presentedTime` (0 =
dropped) and `drawableID`. Every 2 s it logs presents/s, shown vs dropped, the interval between shown frames,
present-to-screen latency (presentedTime minus the time of the present call), nextDrawable time, pacer waits,
and the window's state as AppKit reports it on the main thread (`occlusionState`, visible, key, frame,
screen). After 60 presents and after each ResizeBuffers it also logs the layer's properties as read on the
present thread and on the main thread.

**Layer properties.** Read back on the main thread after 60 presents, the model layer has exactly what the Wine
thread set, with or without a flush (`displaySync true maxDrawables 3 drawableSize 1280x720 pixelFormat 80
framebufferOnly true opaque true`). The properties the drawables depend on take effect without a commit:
while frames are shown, the layer is display-synced (shown interval 8.33 ms, nextDrawable waits ~7.6 ms
median), and the drawable size and format are right (the HelloWorld sample captures pass).

**Three regimes, on both paths** (D3D12HelloTriangle, `Present(1, 0)`, 12–16 s runs, 2 s windows):

| regime | presents/s | shown/s | nextDrawable med | when |
|---|---|---|---|---|
| shown | ~120 | ~120 | 7.5 ms | first 1–2 s of most runs; whole runs when the screen was being watched |
| paced, dropped | ~120 | 0–30 | 7.6 ms | most windows in this session (window "visible" to AppKit or hidden) |
| uncapped, dropped | **1,400–3,400** | 0 | **0.01–0.05 ms** | sometimes, mid-run, after a shown phase |

All three appear in runs of the same build with `M4DX_LAYER_COMMIT=0`, `=1` and `M4DX_MACVIEW=appkit`. In the
interleaved set of 6 runs (#251's build + the trace, 2 rounds of default / appkit / default + flush):
default r1 paced-dropped, appkit r1 paced-dropped, flush r1 **uncapped** 1,600–2,100/s, default r2
paced-dropped, appkit r2 **uncapped** 2,000–2,450/s, flush r2 **uncapped** 1,400–1,750/s. Earlier runs of
`M4DX_LAYER_COMMIT=0` went shown → uncapped (2,170/s) mid-run. In the uncapped windows AppKit still reports the
window as visible (`occlusionState` 0x2002, on the active space, not miniaturised). Hiding the window
(presentbench `HIDE=1`, `ShowWindow(SW_HIDE)`) gives the paced-dropped regime (120/s, all dropped), not the
uncapped one. So the uncapped regime belongs to the display/compositor state (here: a remotely used Mac
whose panel was not being refreshed), not to the window. The ~1,800/s vs ~120/s in #251 was this regime in one
run and not in the other, not a difference between the two paths.

Why it matters: in the uncapped regime a SyncInterval 1 app runs as fast as the GPU and CPU allow, with
nothing on screen (HelloTriangle: 3,000+ frames/s). That is wasted power: the machine was on battery for part
of this session. D3D12 doesn't do this. With SyncInterval n ≥ 1 a flip-model present retires at the n-th
vblank of DWM's composition, which keeps running whether or not the window can be seen. Minimised windows are
the known exception: Present returns `DXGI_STATUS_OCCLUDED`, and games are expected to throttle.

## 3. Fix: hold SyncInterval n ≥ 1 to refresh / n (`M4DX_PRESENT_PACE`, on by default)

`pacing::Pacer`, one per swapchain, runs in `present_now` before `nextDrawable`. It is a GCRA leaky bucket
with period n × T, where T is 0.99 / (the fastest active display's refresh rate). It lets the app run up to 3
frames ahead, then sleeps until the next slot. SyncInterval 0 resets it and never waits. A display-synced layer
whose frames are shown is already held to T, by `nextDrawable`. With the 1 % slack the bucket never fills
there, so the pacer adds no wait. It only acts when presents outrun the display: the uncapped regime, and
SyncInterval 2–4, which before ran at the full refresh rate and now run at refresh / n, as in D3D12. The
refresh rate is read through CoreGraphics (`CGGetActiveDisplayList` + `CGDisplayModeGetRefreshRate`, any
thread, no AppKit) at creation and every 600 presents; 120 Hz if no display reports one. Cost: one
`CACurrentMediaTime` per present.

Unit tests (`cargo test pacing`): 34 back-to-back SyncInterval 1 presents against a 100 Hz period take
0.30 s (4 immediate, then one per 10 ms). 19 at SyncInterval 2 take 0.30 s. 200 at SyncInterval 0 don't wait.
Presents 1.5 periods apart never wait.

**presentbench ABBA, visible window, `M4DX_PRESENT_PACE=0` vs `1`** (on AC, 4 rounds × ABBA = 8 runs per arm,
medians of the per-run median frame time, range in brackets; another agent's vkd3d run overlapped rounds 1–3 of
the GPU-light config and rounds 2–3 of the CPU-bound one, the rounds without it give the same medians):

| config | pace=0 frame ms | pace=1 frame ms | Present ms (0 / 1) |
|---|---|---|---|
| CPU-bound near refresh (`SYNC=1 CPU_US=7000 LISTS=4 DISPATCHES=100`) | 8.331 (8.322–8.332) | 8.331 (8.321–8.338) | 1.280 / 1.276 |
| GPU-light, display-bound (`SYNC=1 CPU_US=0 LISTS=1 DISPATCHES=10 ITERS=100`) | 8.332 (8.326–8.348) | 8.331 (8.326–8.335) | 8.253 / 8.258 |

Neutral within noise. These runs fell in the shown regime (frames on screen), where the pacer is expected to do
nothing. An earlier ABBA of the same build, run on battery, was neutral too (8.350 / 8.351 and 8.198 / 8.202).

HelloTriangle, uncapped regime: `M4DX_PRESENT_PACE=0` ran at 3,040–3,440 presents/s (r4, 3 of 5 windows). No
`=1` run happened to fall into the uncapped regime (it comes and goes with the display state). In two `=1`
runs, though, the pacer waited 39 and 61 times (75 and 163 ms) during the shown → dropped transition, where
`=0` runs went uncapped, and those runs stayed at 118–120/s.

## 4. The layer commit (`M4DX_LAYER_COMMIT=1`, opt-in)

Flushing the Wine thread's implicit transaction (`+[CATransaction flush]`) after `create`, after a
`displaySyncEnabled` toggle and after ResizeBuffers is what Apple's documentation asks of threads without a run
loop. On the macdrv path it changed nothing measurable: same properties read back, same regimes, same pacing.
So it stays opt-in, to keep the default byte-identical, and is there for whoever touches the layer's
non-drawable properties from the Wine thread (`opaque`, `contentsScale`, `colorspace`, filters). Those are the
render-server-side ones that do need a commit, as #251's blank AppKit window showed.

## 5. V-sync semantics vs D3D12

| D3D12 | native | M4DX now |
|---|---|---|
| SyncInterval n ≥ 1 | each frame shown for n vblanks; app held to refresh / n | display-synced layer; held to refresh / n by nextDrawable when shown, by the pacer otherwise (n ≥ 2: pacer only, so rate right, but a frame isn't held for exactly n vblanks) |
| SyncInterval 0, no flag (flip model) | uncapped, no tearing (newest frame at next vblank) | display-synced FIFO: capped at refresh (unchanged; `M4DX_ALLOW_TEARING=1` uncaps, and in a composited window that doesn't tear) |
| SyncInterval 0 + `ALLOW_TEARING` | uncapped, tears in fullscreen | not reachable: dxgi reports the feature unsupported |

Left for later: SyncInterval 0 as "uncapped, no tearing" (`displaySyncEnabled = false` is that in a
composited window; in direct-to-display fullscreen it tears) needs a decision on defaults, plus the Present
flags passed to the unix side. Exact n-vblank holds for n ≥ 2: `presentAfterMinimumDuration`.

## 6. Latency: `M4DX_DRAWABLES=2` (opt-in, default unchanged)

While shown, D3D12HelloTriangle's present-to-screen latency is 31.9–32.3 ms median at 120 Hz: about 4 frames.
That is 3 drawables queued (`maximumDrawableCount` 3) plus the one on screen, because a GPU-light app runs
ahead until nextDrawable blocks. On Windows, flip model with 2 buffers plus the sample's per-frame fence wait
keeps it at about 2 frames. `M4DX_DRAWABLES=2` (new, opt-in) sets the drawable count to 2 for measuring this.

**`M4DX_DRAWABLES=3` (default) vs `2`, ABBA on AC, no vkd3d running, frames shown throughout:**

| test | 3 drawables | 2 drawables |
|---|---|---|
| D3D12HelloTriangle present→screen ms, median of 2 s windows (3 rounds × 2 runs × 5 windows per arm, first window skipped) | 32.32 (32.31–32.34) | **23.99** (23.97–24.02) |
| D3D12HelloTriangle presents/s | 120.0 | 120.0 |
| presentbench GPU ~7.6 ms/frame (`SYNC=1 CPU_US=0 LISTS=4 DISPATCHES=100 ITERS=10500`), frame ms, 6 runs | 8.331 (8.328–8.334) | 8.329 (8.326–8.334) |
| presentbench GPU ~8.1 ms/frame (same, `ITERS=11200`), frame ms, 6 runs | 8.332 (8.324–8.351) | 8.332 (8.326–8.336) |

(GPU time per frame from uncapped runs, `M4DX_ALLOW_TEARING=1 SYNC=0`: ITERS 8000 / 12000 / 16000 → 6.0 / 8.5 /
11.4 ms.) Two drawables cut a GPU-light app's present-to-screen latency by one frame (8.3 ms at 120 Hz) and, in
presentbench, cost no throughput even at ~97 % of the refresh interval. presentbench has a fixed GPU load per
frame, though; a game whose frame times vary around the refresh interval can still lose frames with only one
drawable to spare, so the default stays at 3 until a live game check.
