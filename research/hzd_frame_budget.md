<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Horizon Zero Dawn: where a native frame's GPU time goes (25-26 Dec 2026)

Question: HZD at native resolution runs at about 49.6 fps on the M2 Pro and should reach 60. What does each pass cost, what has been
tried, and what is still open?

Machine for every number: **M2 Pro, 16-core GPU (Apple8), macOS 27.2.1, M4DX**. **[M]** measured, **[D]** derived, **[G]** guess.
Scene: one save, camera standing still, daylight, a campfire, grass and snow. 1814x1178, no upscaling, TAA; textures and anisotropic filter
Ultra, model quality, shadows, reflections, clouds and AO Medium.
Every pass is in [data/hzd_passes_1814x1178.csv](data/hzd_passes_1814x1178.csv). Shaders are named by the first 8 digits of their bytecode hash (`M4DX_SHADER_DUMP` names).

## Short answer

- Live: median 49.6 fps = 20.2 ms [M]. 16.7 ms is the target, so **3.5 ms (17 %) are missing**. The GPU is the limit: 20.0 ms busy in the first trace [M].
- **11-14 ms grow with the pixel count, 6-9 ms don't** [D].
- The big blocks are the G-buffer (4.0 ms), about 5 ms of full-screen shaders, compute and copies (3.6 ms), the depth prepass (1.3) and shadow maps (1.1).
- **No single change worth 0.5 ms or more with an equal picture was left** after this work, except compression of render targets (`M4DX_RT_COMPRESS_SELF`, now on main as an opt-in).
- Of the nine largest full-screen shaders, eight were compared with a direct Metal version. The converter's code was as fast in seven; the eighth loses 0.18 ms to texture fences (#365).

## Where the numbers come from

Two Metal System Traces of the same 10-frame capture, replayed offline, with `M4DX_PASSLOG` from the same process and passes matched one to one per frame:

| | Trace A (25 Dec, 00:52) | Trace B (25 Dec, 08:55) |
|---|---|---|
| GPU busy per frame | 20.0 ms (mean of 22 frames) | 18.5 ms (median of 5 repeats of capture frame 2; 18.6 over 45 frames) |
| vertex / fragment / compute | 4.0 / 13.5 / 3.8 ms | 3.9 / 12.2 / 3.8 ms |
| Used for | blocks, pixel/fixed split | the pass tables here and the CSV |

Why B is shorter was not separated (another replayer build and architecture). **Use B for proportions; a live frame is about 7 % longer.**
The frame has 136-142 passes depending on the frame, so a median by position over all frames mixes different passes. B therefore uses only repeats of one frame.

## Render passes by role (trace B) [M]

"Share" counts every moment of GPU time once: where encoders overlap, the time is divided between them, so the rows add up. Vertex and fragment are the plain
channel times. MB = pixels x bytes per pixel of loads / stores, **before** compression (not measured bus traffic). Roles come from the shaders' inputs and targets;
those marked "?" were not verified.

| Role | Passes | Draws | Vertex ms | Fragment ms | Share ms | Load / store MB |
|---|---|---|---|---|---|---|
| **G-buffer** (5 colour + D32S8) | 3 | 494 | 1.19 | 2.85 | **4.02** | 203 / 212 |
| **Depth prepass** | 5 | 272 | 0.69 | 0.61 | **1.31** | 43 / 71 |
| **Environment light** `49ecf11b` | 1 | 1 | 0.05 | 1.25 | **1.28** | 36 / 36 |
| **Shadow maps** (2048² and 1024², D32F) | 15 | 766 | 0.74 | 0.89 | **1.11** | 176 / 214 |
| **Sun and shadow lookup** `b5b3e24d` | 1 | 1 | 0.02 | 1.06 | **1.07** | 30 / 30 |
| Forward-lit materials | 1 | 7 | 0.11 | 0.62 | 0.72 | 36 / 36 |
| Ambient light `30f42dfa` (907x907) | 1 | 1 | 0.01 | 0.58 | 0.54 | 7 / 7 |
| Half-resolution depth, depth chain, ambient occlusion | 20 | 20 | 0.30 | 0.40 | 0.53 | 20 / 21 |
| Post composite `92831b78` | 1 | 1 | 0.01 | 0.50 | 0.51 | 11 / 11 |
| Effects upsample and transparent | 1 | 17 | 0.04 | 0.45 | 0.49 | 36 / 36 |
| Temporal filter `e680778e` (role by its place) | 1 | 1 | 0.01 | 0.43 | 0.44 | 17 / 17 |
| Sky and fog composite `bbe87d1a` | 1 | 1 | 0.01 | 0.30 | 0.31 | 17 / 34 |
| Bloom chain, 453x294 to 28x18 and back | 29 | 29 | 0.19 | 0.26 | 0.30 | 8 / 10 |
| Edge filter `6f6959e7` | 1 | 1 | 0.01 | 0.26 | 0.27 | 9 / 9 |
| Local lights `79796c3e` | 1 | 1 | 0.01 | 0.22 | 0.23 | 28 / 28 |
| Reflection resolve | 3 | 3 | 0.02 | 0.21 | 0.22 | 13 / 13 |
| Composite copy `b8dc3a9c` | 3 | 2 | 0.02 | 0.20 | 0.21 | 17 / 30 |
| Environment cube faces and small helpers | 6 | 11 | 0.05 | 0.17 | 0.21 | 2 / 5 |
| Small chain after bloom | 10 | 10 | 0.05 | 0.13 | 0.19 | 4 / 12 |
| Half-resolution effects | 2 | 9 | 0.06 | 0.11 | 0.17 | 13 / 13 |
| Small full-screen lighting steps | 3 | 3 | 0.05 | 0.15 | 0.16 | 92 / 92 |
| Fog/cloud helpers (?), 904x588 | 4 | 4 | 0.02 | 0.14 | 0.16 | 13 / 13 |
| Everything else | 29 | 27 | 0.16 | 0.46 | 0.52 | 19 / 45 |
| **All render passes** | **142** | **1682** | **3.87** | **12.22** | **15.0** | **854 / 999** |

- 107 of the 142 passes hold one draw. The 77 one-draw passes of 453x294 or smaller take 1.28 ms of channel time (0.50 vertex, 0.77 fragment), 0.94 ms of share.
  A 28x18 pass still costs about 10 us: that is the price of a pass, not of pixels.
- **G-buffer pass 6** alone: 481 draws, 99 shader pairs, vertex 1.12 + fragment 2.77 = 3.90 ms, loads 62 MB, stores 70 MB. Its targets are RGBA8 sRGB, RGBA16F, RG16, RGBA16F, RGBA8 and D32S8.
  The fifth colour target is written only by the last 4 of the 478 draws the game issues there.
- **The prepass exists for cut-out geometry:** 78 of its 88 pipeline changes go to pixel shaders with discard, 3 of 155 in the G-buffer [D].
- The 2048² shadow maps are drawn interleaved: the draws change map between them, so there are 11 passes, all but the first with a full load.

## Compute and copies (trace B) [M]

3.75 ms of compute-channel time, 3.6 ms of share. The trace shows encoders, not single dispatches; names are matched by order, which is weaker than for render passes.

| Where | Share ms | Contents |
|---|---|---|
| Before the first pass | 0.72 | 43 dispatches of `feb62656` (skinning or simulation [G]) and small jobs |
| After the lights, before the reflection blur | 0.83 | a depth copy, then one encoder with 22 dispatches: environment cube mips and reflections (0.73) |
| Around the sun pass | 0.90 | a copy (0.08) and three encoders of 0.27-0.28 each; what they do was not worked out |
| Copies around the G-buffer | 0.29 | G-buffer and depth copies |
| Before the effects upsample | 0.24 | two texture copies |
| The rest | 0.64 | AO, shadow culling, half-resolution jobs |

All texture copies together cost 0.74 ms in trace A and 0.82 ms when removed; the game asks for them.

## Pixels, overlap, compression

- **Pixel part and fixed part** [D]. By the size of the targets (trace A): 13.8 ms grow with the pixels, 5.5 don't, 0.7 can't be split. Second way, from DLSS Quality live
  (16.45 ms at about 1209x785, MetalFX about 2.3 ms): 10.8 and 9.3 ms. Hence 11-14 and 6-9.
- **Overlap** [M]. Vertex + fragment + compute add up to 1.3 ms more than the busy time, so only 1.3 ms run beside something else. Consecutive passes whose wait names the
  pixel stage (11 pairs per frame) never overlap; of those without such a wait (107 pairs) 73 % do.
- **Compression** [M]. Colour loads and stores per frame, before compression: 644 MB on compressed targets, **455 MB on uncompressed ones**. ShaderWrite usage turns
  lossless compression off on Apple8 (`:W` in the CSV; [rt_compress.md](rt_compress.md)). Of the 18 drawn uncompressed targets only 5 really are UAVs. The others carry a
  mark from this or an earlier session: UAV use, or a shader that reads a target it also writes.
- **Hidden work** [M]. 204 draws have no visible sample at all (0.53 M indices). By instance, 27 % of the G-buffer's and 36 % of the shadow maps' indices are hidden. Overdraw in the G-buffer is about 1.3x.
- **Stores nobody reads:** 11.5 MB per frame, 10.7 of it the final depth. Nothing of a useful size could be memoryless.

## What a block is worth: removal tests [M]

Offline replay of one frame, 25 repeats per run, 2 runs per arm, base 18.58 ms (4 runs, 18.40-18.75), equal GPU clock. These arms break the picture on purpose. Blocks don't add up.

| Removed | ms |
|---|---|
| 31 full-size full-screen draws | -5.00 |
| Prepass and G-buffer draws (763) | -4.21 |
| 69 compute jobs on the main queue | -2.21 |
| Forward and transparent draws (27) | -1.17 |
| Shadow map draws (766) | -1.14 |
| 14 copies | -0.82 |
| Bloom and exposure chain (39 draws) | -0.66 |
| Ambient occlusion (27 draws) | -0.51 |
| 69 async compute jobs | -0.07 |

## Full-screen shaders [M]

Fragment time per frame, 10th percentile over 37-43 traced frames. "Metal" is a mechanical translation of the same shader into MSL; "empty" is the pass without shader work.

| Shader | Original us | Metal us, 2 runs | Empty us |
|---|---|---|---|
| `49ecf11b` environment light | 1244 | 1269 / 1241 | 60 |
| `b5b3e24d` sun and shadow | 1053 | 1079 / 1052 | 54 |
| `30f42dfa` ambient | 575 | 603 / 573 | 17 |
| `92831b78` post composite | 504 | 497 (with the same fences, later run; original there 498) | 51 |
| `e680778e` temporal filter | 442 | not translated | 105 |
| `bbe87d1a` sky and fog composite | 305 | 317 / 298 | 113 |
| `6f6959e7` edge filter | 268 | 270 / 265 | 27 |
| `79796c3e` local lights | 227 | 239 / 215 | 86 |
| `b8dc3a9c` composite copy | 159 | 180 / 157 | 122 |
| Sum | 4775 | | 635 |

- Ceiling of all shader work on these nine: 4.1 ms, only if they cost nothing.
- MSC puts a fence before every read of a read-write texel buffer. `92831b78` has 4 of them, writes no texture, and takes about 0.18 ms longer for it. #365 (`M4DX_UAV_READS`) removes them where nothing is written.
- No register spilling in any main program. The Metal versions differ in about 1 % of the pixels, nearly all by one step of 255, so they are a measurement, not a replacement.

## What helped

| Change | Result | State |
|---|---|---|
| Six more targets compressed, with a check for draws that read their own target (`M4DX_RT_COMPRESS_SELF=1`) | replay -0.58 ms ±0.10; live, 6 runs per arm: 49.0 -> 51.0 fps (+4.1 ±3.4 %; one slow run in the off arm, +2.8 % without it), GPU 20.59 -> 19.93 ms | on main (#381), opt-in |
| Read-only UAVs without fences (`M4DX_UAV_READS=1`) | live, 6 per arm: 49.42 -> 49.98 fps (+1.15 ±0.81 %) | #365, open: more small events in the pop scan, not explained |
| The first one plus `M4DX_TS_MERGE=auto` and `M4DX_PRESENT_QUEUE=inline` | live, 6 per arm: 49.65 -> 51.37 fps (+3.5 ±0.8 %), frames over 25 ms 3.0 -> 1.0 % | opt-in |
| Bloom chain as dispatches in one encoder, bench only (28 steps, same sizes) | 469 -> 250 us, 7.8-7.9 us saved per step, no differing bit | not built; about 0.2 ms for bloom, at most about 0.45 for all four chains (62 passes) [D] |

The last live row used Apple/AMD ids. With NVIDIA ids a short check (2 runs per arm) showed 50.5 against 50.3 fps, so there the gain is **not confirmed**.

## Closed, with the reason

| Idea | Result | Why it is closed |
|---|---|---|
| Compress every candidate | 0.72 ms ±0.06 for 13 targets | upper limit only; the history targets among them gain nothing (+0.02 ms), the three decal targets (0.26 ±0.10) would need two copies of 34 MB each frame |
| Leave out pixel shaders without effect (521 depth-only draws) | -0.01 ms | nothing to gain |
| Unbind the G-buffer target that 474 of 478 draws don't write | +0.45 ms with the extra pass, -0.05 without it | worse, and no gain even as an upper limit |
| Drop draws without a visible sample | -0.07 ms, for free | finding them costs more |
| Merge the interleaved shadow maps | 19.61 -> 19.72 ms, 6 runs each | 5 passes fewer, no gain |
| Vertex-side UAV use not counted as pixel-side | -0.02 ms (-0.22 to +0.18) | built and measured |
| Drop the depth prepass | not run | discard would move into the G-buffer and defeat hidden-surface removal |
| G-buffer and lighting in one pass | not run | AO, reflections and shadows run in between and read depth and G-buffer |
| Shadow maps behind the G-buffer's pixel work | at most 0.25 ms [D] | needs reordering of the game's lists |
| Copies replaced by reading the original | at most 0.1 ms [G] | later draws write depth again |
| Joined passes over timestamps; `M4DX_FAST_DIV` | 0 | HZD has nothing to join; 0 of 501 shaders change |
| Half precision in the lighting shaders | no gain | and the picture changes |
| Minimum-LOD clamp off (MSC flag) | -0.08 % ±2.73 % | undecided, and needs proof that no view sets a clamp |

## Open

1. **Decals through framebuffer fetch** (at most 0.26 ms ±0.10). `581fb39f`, `c0167d4d` and `b3821d79` read G-buffer targets that they also write, which keeps three targets uncompressed. In all 60 draws of the
   capture every such read is at the draw's own pixel (scale 1, offset 0 in the constant buffer, checked on the processor). A variant that fetches from tile memory could let them be compressed. Open: overlapping decals
   in one pass (fetch sees earlier ones, the texture read doesn't), the attachment limit, and pictures. M4DX would have to check scale and offset at every draw.
2. **Chains of small passes as dispatches** (see the bench above). Risks: interpolated coordinates, implicit mip level and rounding to 16-bit float in the real shaders; blended passes must stay passes.
3. **The G-buffer's 2.8 ms of fragment time** is spread over 99 shader pairs and has no per-material numbers.
4. **The compute before the first pass** (0.72 ms) and the 22-dispatch encoder (0.73 ms) have not been broken down.
5. ~~Vertex time of the prepass and G-buffer (1.9 ms) follows the number of different shader pairs.~~ Closed on 28 Dec: a correlation, not the first use of a program ([hzd_limits.md](hzd_limits.md), with the full stops between calls and the limits of the big shaders).

With everything above that works, 18.8-19.2 ms are expected [G]: **about 2.1-2.5 ms stay missing.**

## Limits

One scene with little transparency, camera still. Settlements and fights may cost more. Pass times are trace intervals, not savings. M4DX's own `busy` counter loses about 5 ms per frame here because async compute
runs beside the main queue; don't use it for budgets.
Method: `tools/replay/pass_cost.py` and `tools/trace/metal_trace.py`, matched frame by frame.
