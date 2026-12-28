<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Sending less geometry to the GPU: five attempts, all closed (25-26 Dec 2026)

Why: vertex work is the largest part of the frames that miss 60 fps by the most ([unreal_frame_budgets.md](unreal_frame_budgets.md)), and only 5-7 % of the triangles are visible.
Machine for every number: **M2 Pro, 16-core GPU (Apple8), macOS 27.2.1**, recorded frames replayed offline, camera still. **[M]** measured, **[D]** derived, **[G]** guess. The limits were fixed before each test.

## Short answer

| Idea | Best case measured | Own cost included? | Closed because |
|---|---|---|---|
| G-buffer from a list of the triangles visible after the prepass | hub -2.46 ±0.47 ms, walkway -5.11 ±0.24 | no | limit 2.5 ms in the hub, missed by 0.04 (in truth undecided); edge pixels change |
| Groups of 64 triangles, tests a GPU can make, all passes | hub -1.39 ±0.26, walkway -3.03 ±0.35 | no | limit 2.0 ms |
| The same with dropped triangles overwritten in place | not timed | - | edge pixels change |
| Hidden instances taken out after the prepass | walkway -4.81 ms | no | limit 5.5 ms; finding them costs about 2.4 [G] |
| Shadow culling beside the G-buffer's vertex work | hub -0.10 ±0.07 | yes | limit 1.0 ms |

## What is in the frames [M]

Triangles, exclusive in this order. "Not judged" are positions read from textures.

| | Triangles | Not judged | Off-screen | Turned away | No pixel centre | Hidden | Visible |
|---|---|---|---|---|---|---|---|
| Satisfactory walkway, all passes | 13.18 M | 19.6 % | 7.2 % | 34.8 % | 20.5 % | 12.3 % | 5.5 % |
| of it the G-buffer | 5.71 M | 21.3 % | 5.5 % | 35.0 % | 22.6 % | 13.7 % | 1.9 % |
| Returnal G-buffer | 1.66 M | 20 % | 44 % | 16 % | 4 % | 12 % | 4 % |
| Returnal shadow maps | 5.80 M | - | 24 % | 32 % | 24 % | 10 % | 9 % |

- Groups of 64 with tests a GPU can make drop 46.3 % of the walkway's indices and 41.2 % of the hub's. Without the depth test only 6.8 % and 12.9 % remain, so it all rests on depth.
- Even perfect lists for every pass leave the walkway at 22.7 ms, 6 ms above the goal.

## Why shortened lists change the picture on Apple8

**If two visible triangles share vertices in one draw, the M2 Pro shades pixels at their common edge together, and they get other texture gradients.** It happens with up to 64 triangles between them in the
index list and not with 128 (nothing in between was tried). Dropping hidden triangles moves neighbours closer together, so other edge pixels are treated this way. Depth and stencil stay identical.

| Bench, pixels that differ from the full list | Result |
|---|---|
| Shortened list, grid of 259,200 triangles, 59 % of its groups hidden | 15,249 of 833,908 |
| Dropped triangles overwritten with three equal indices, order kept | 9,537, the same in 5 rounds |
| Two triangles with off-screen or turned-away ones dropped between them | 0 at every distance |
| The full list repeated | 0 in four rounds, 14,812 in one |

- So any method that shortens index lists on this GPU changes single edge pixels. Whether that counts as "the same picture" is a decision for people. Nobody has looked at it in motion.
- An empty triangle costs 0.06-0.09 ns inside a mesh; drawing a hidden one costs 0.97 ns in the same bench.
- The indirect draw structure alone costs 1.1 ms (hub) to 1.7 ms (walkway) with nothing dropped.
- **The game's culling writes its instance lists in another order in every run.** Lists prepared for a frame meet the wrong instance in the next, so they have to be made after the game's culling, in the same frame.

## Bounds from the shader alone

Value ranges run through the vertex shader (affine arithmetic) instead of real vertices prove 28.6 % of Returnal's prepass + G-buffer + shadow triangles droppable (limit 30, real vertices 34.2) and 36.9 % of the walkway's
G-buffer (limit 40, real vertices 41.8) [M, processor only]. No real vertex fell outside its range. Where a shader is provable little is lost, but only a third of Returnal's shadow triangles were provable.

## Hidden instances

- About 4 of 10 G-buffer indices on the walkway belong to instances without a visible pixel. Taking out 7.2 M G-buffer and 2.2 M velocity indices saved 4.81 ms of 34.14 [M], 0.51 ns per index.
- Depth is identical, and so are the game's next occlusion answers [D]. Some G-buffer edge pixels differ here too.
- **Unreal's own switches do part of it:** `r.InstanceCulling.OcclusionCull=1`, `ForceInstanceCulling=1` and `OcclusionQueries=1` took GPU busy from 33.0 to 31.2 ms with a still camera (27.2 -> 28.8 fps), but gave nothing over a camera sweep
  (22.89 and 23.16 ms off, 23.07 and 22.42 on). `OcclusionCull=1` is already this game's default. Closed.

## Work beside the vertex stage isn't free

The hub's shadow culling (1.39 ms of compute) reads nothing that the G-buffer writes; only shared memory and six small updates tie it to that place. Moved by hand, with every real dependency kept, it did run beside the G-buffer: 1.417 ms of
overlap instead of 0.006. **Busy time stayed the same (18.565 -> 18.561 ms),** because the G-buffer's vertex work grew from 3.20 to 4.53 ms. Pictures equal.
The guess that a vertex stage using a fifth of its arithmetic rate leaves room was wrong. What the two compete for isn't known. This also speaks against moving other compute beside vertex-heavy passes on this GPU.

## Also closed

| Idea | Reason |
|---|---|
| Reordering index lists | Unreal's meshes are already well ordered (-2 to +5 %); HZD at most about 0.2 ms [D] |
| Merging identical vertices in depth-only draws | HZD about 0.1 ms [D]; Unreal 0-2 % fewer vertices |
| Reusing prepass positions in the G-buffer | only 6.9 of 20.4 M walkway indices repeat an earlier draw with equal positions |
| Shadow maps kept while nothing changes | hub: 0 of 289 shadow draws have the same positions in two consecutive frames |
| Mesh shaders | no hardware acceleration before Apple9 |

## Not tested

- Velocity and G-buffer in one geometry pass. In the ten walkway frames every direct velocity draw has a G-buffer draw of the same index count and instance count, and almost none is in the prepass. 1.75 ms for the direct draws, up to 3.1 for all [D]. Edge pixels open.
- Dropping only off-screen groups keeps the picture in the two-triangle test. It is worth something in Returnal only (walkway: about 4-5 % of the G-buffer).
- All of this on Apple9 or later, where the edge shading and the overlap may differ.
