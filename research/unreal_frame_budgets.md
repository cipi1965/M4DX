<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Satisfactory, Returnal, Hellblade, Artisan: where a native frame's GPU time goes (25 Dec 2026)

Companion to [hzd_frame_budget.md](hzd_frame_budget.md). Question: what does each game miss to reach 60 fps (16.7 ms) at native resolution with unchanged settings, and what is the time spent on?

Machine for every number: **M2 Pro, 16-core GPU (Apple8), macOS 27.2.1**, window 1814x1178. **[M]** measured, **[D]** derived, **[G]** guess. Block costs marked "removal" are what the replayed frame
gets faster when the block's commands are left out; they are real savings but don't add up. "Interval" is the time from a Metal System Trace.
Builds are from 24-25 Dec, before joined passes (#370) and short divisions (#368) reached main.

## Short answer

| Scene | Now | Missing | With #368 and #370 |
|---|---|---|---|
| Hellblade, tested spot | 11.1 ms, 81-91 fps [M] | reached | - |
| Artisan, tested spot | 14.4 ms, 68-71 fps [M] | reached, 2.3 ms spare | - |
| Satisfactory, first save | 61-65 fps [M] | reached on average | - |
| Satisfactory megabase, inside ("hub") | replay 23.0 ms, live about 21 | 4.4-6 ms | 20.1 ms [M, replay] |
| Satisfactory megabase, overlook ("walkway") | replay 32.4 ms, live 29 fps on 18 Dec | about 16-18 ms | 29.5 ms [M, replay] |
| Returnal, fixed test spot | 32.35 fps = 30.9 ms [M, 14 runs] | 14.2 ms | about the same (below) |

- **The walkway and Returnal can't be closed by translating the same work better** [D]. D3DMetal needs nearly the same time in both (walkway vertex work 19.5 ms against 20.5; Returnal level with D3DMetal 3).
- **Vertex work is what they share:** 20.5 of 38.8 ms on the walkway, 8.0 of 22.1 in the hub, 8.9 ms of channel time in Returnal (FSR Balanced) [M]. Attempts to reduce it: [less_geometry.md](less_geometry.md).
- One spot per game. Heavy scenes in Hellblade and Artisan were never measured.

## Satisfactory megabase [M]

Trace of recorded frames, camera still, by interval:

| Block | Hub ms (vertex / pixel) | Walkway ms (vertex / pixel) |
|---|---|---|
| G-buffer | 5.2 (4.04 / 1.18) | **13.8** (11.83 / 2.00) |
| Compute | 5.9 | 6.3 |
| Late full-size passes (fog, translucency) | 2.2 (0.20 / 2.03) | 7.2 (0.30 / 6.89) |
| Velocity | 0.8 (0.73 / 0.07) | 3.8 (3.32 / 0.48) |
| Depth prepass | 1.4 (0.97 / 0.39) | 2.4 (1.86 / 0.53) |
| Shadow maps | 2.8 (1.68 / 1.14) | 2.3 (1.25 / 1.09) |
| Lights | 2.7 (0.08 / 2.69) | 1.1 (0.07 / 1.05) |
| Post, UI, occlusion boxes, small passes | 1.2 | 1.3 |
| **Total** | **22.2** | **38.2** |

By removal:

| Removed | Hub, frame 5 (23.6 ms) | Walkway, typical frame (34.3 ms) |
|---|---|---|
| G-buffer | 8.0 | 14.5 |
| Velocity | 1.2 | 4.0 |
| Instance culling (one compute shader) | 3.6 | 3.6 |
| Shadow maps | not run | 2.5 |

- **An interval is not a cost.** One walkway velocity pass shows 1.41 ms in the trace and saves 0.15 ms when it is removed.
- **The instance culling shader** goes through up to 5.9 million instances per frame. It is limited by arithmetic: 1,760 instructions after #368, 2,263 before. All other possible savings in its code come to at most 0.5 ms [D].
- **G-buffer vertices are dear because of the game's shaders:** 605 instructions and 121 output bytes per vertex, against 349 and 21 in the prepass, weighted by index count.
- **The vertex stage isn't limited by arithmetic** (about a fifth of the rate is used [D]), but work beside it isn't free either, see less_geometry.md.
- 1,939 indirect draws with 0 instances cost 0.33 ms per walkway frame, about 0.17 us each. M4DX issues no surplus draws.
- **The game's draw list changes while the camera stands still:** 14.3 to 32.5 million direct indices per frame, 25.6 to 38.7 ms. One mesh of 137,292 indices is drawn with 2 to 33 instances. This looks like the game's own occlusion behaviour (it tests 16 boxes per query).
- Almost no two kinds of work overlap: 0.11 ms per hub frame. Gaps between encoders: 0.7 ms per frame.

### The 125-225 ms frame once a minute is Unreal's garbage collection
- In 55 of 55 megabase starts it comes 55-57 s after loading, and again 61.1 s later. Unreal's stock interval is 61.1 s. That it is the collection is derived from this match; no log line says it.
- **D3DMetal 4.0b3 has it too:** 101 ms above the usual frame (5 starts) against 104 ms with M4DX in the same nights (19 starts). M4DX is idle in it: submit thread time, submits and GPU work all fall by the length of the pause.
- So long-frame counts in this game should name it separately. A test window has to be over 40 s to contain it.

## Returnal, upscaling off [M]

By removal, one recorded frame, **one run each, read as ±1 ms**, base 33.9 ms (a later job measured 32.4 for the same frame):

| Block | ms | Contents |
|---|---|---|
| Prepass, G-buffer, velocity together | 9.1 | 1,090 draws, 10.6 M indices |
| Shadow maps and their copies | 4.9 | 1,435 draws, **16.4 of the frame's 27.5 M indices**; pixels only 0.6 |
| Async compute | 4.8 | 70 dispatches; global illumination 3.6, simulation 1.3 |
| Lights and light volumes | 4.1 | 242 draws |
| Simulation on the main queue | 3.3 | 340 small dispatches |
| Reflection composite, blurs | 3.1 | |
| Transparency | 1.8 | 78 draws, about 40 shaders |
| Screen-space compute | 1.6 | 18 dispatches |
| Volume fog 1.3, first list 1.3, bloom and tone mapping 1.2, temporal resolve 1.0, second composite and UI 1.0 | 5.8 | |

- **Fixed and pixel part** [D]: FSR Balanced (1068x696) runs at 24.8 ms, native at 30.9, so about 21.6 ms don't depend on the scene's pixels. Free pixels would give about 46 fps.
- The G-buffer's share is probably too high: without it the lights read an empty G-buffer and finish early. About 2 ms may belong to the lights [D].
- **Levers, 6 interleaved pairs, base 32.44 ms:** joined passes -0.10 ±0.14 ms, `M4DX_FAST_DIV` +0.13 ±0.27, both -0.21 ±0.20. Pictures equal.
- **Shadow maps that don't change:** about 10 of 16.4 M indices have unchanged inputs, but every large map contains some that change, and only while the camera stands still. At most 2.9 ms [D]. Closed.
- **Texture fences:** in 11 compute shaders every MSC fence comes before any write the same thread can make. About 0.30 ms [D, price measured by adding fences]. #365 covers 1 of the 11, because the others do write later. A rule "no write of this thread can come before the fence" is not built.
- **Depth bounds:** the M2 Pro ignores `setDepthTestMinBound` without an error (4,096 of 4,096 pixels drawn that had to be rejected), so M4DX is right to report the feature as missing there. Not checked on Apple10.
- **Sorting on the GPU:** 183 dispatches are 7 sorts side by side in about 36 dependent steps, 0.3-0.75 ms in all. Merging steps would save about 0.1 ms [D].

## Hellblade and Artisan

| Block | Artisan ms [M] | Hellblade ms [D] |
|---|---|---|
| Lights and full-size passes | 3.9 | 2.8 |
| G-buffer | 3.0 | 2.9 |
| Post and UI | 2.3 | 1.1 |
| Compute | 2.0 | 1.8 |
| Depth prepass | 1.5 | 0.9 |
| Shadow maps | 0.8 | 0.6 |
| Velocity | 0.2 | - |
| **GPU busy** | **13.7** | **10.0** |

- Hellblade's trace ran at 840-970 MHz; the shares are scaled to its untraced 10.0 ms, assuming that all blocks slow down equally.
- Neither has one outstanding block. Their slow frames are mostly uneven timing: the frame after a slow one is short. D3DMetal shows the same pattern in Hellblade.

## Limits

One recorded frame or ten per scene, camera still. Removal arms change what later passes read. The live fps are from several builds and only the same series can be compared.
