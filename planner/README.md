<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Frame-planner prototype (PLAN §3.7, §8 step 5c)

Portable C++20, no Metal. It reads one recorded D3D12 frame in a small text IR and prints the Metal 4 plan the
layer would emit: encoders, load/store actions, in-encoder barriers and cross-encoder waits. It checks the plan
against every dependency in the frame and estimates its cost with the measured cost model (`research/cost_model.md`).

```sh
python3 tools/planner/export_ir.py <HZD-pcshaders>/pc-shaders/perframe/canyonnat_deps.json /tmp/canyonnat.ir
c++ -std=c++20 -O2 -Wall -o planner/planner planner/planner.cpp
planner/planner /tmp/canyonnat.ir [--model m2pro|m5max] [--dump plan.json] [--verbose]
```

The input is the PIX-derived `*_deps.json` that the Windows worker produced (5 HZD scenes). The IR format is described
at the top of `tools/planner/export_ir.py`. It is close to what the PE side will record from real command lists:
resources, queue ops, ExecuteCommandLists boundaries, nodes (render pass / dispatch / copy / clear / discard),
per-node accesses with stage and mip range, and D3D12 barriers.

## What it does
- **Dependencies** are tracked per (resource, mip) in GPU order: raw, tile `load`, war and waw. Discard and aliasing
  mark contents as undefined.
- **Merging**: consecutive render nodes with identical attachments share one encoder unless a dependency forbids it.
  Tile reads, same-attachment writes and VS→VS through memory are allowed; VS→VS costs one V→V barrier. Anything
  the fragment stage writes and a later draw reads through memory forces a split, because F→V barriers are not
  honoured (bench/fvbarrier.m). Dispatch, copy and UAV-clear nodes go into one compute encoder, with an in-encoder
  barrier only where a dependency exists.
- **Clear folding**: a ClearRTV/DSV becomes the Clear load action of the next render pass on that target, when nothing
  touches it in between.
- **Load/store inference**:
  - Load becomes DontCare after a discard or aliasing.
  - Store becomes DontCare when the next access, wrapping into the next frame, is a full overwrite.
- **Waits**: each encoder waits only on its real producers, at the earliest stage that consumes their output, after a
  transitive reduction. Queue ops (signal/wait/present) are hard window boundaries.
- **Reorder** (conservative): a render node moves back to join the last earlier pass with the same attachments,
  provided it passes no producer of its own inputs and crosses no queue op.
- **Invariant check**: every cross-encoder edge must be ordered and covered by a wait path. All 5 scenes give 0 violations.

## Results (2026-12-04, run on M2 Pro / macOS 27.0.1; costs are model estimates, not GPU timings)

The estimate (µs per frame) covers encoder fixed costs, tile load/store bytes and sync only. Shader work is excluded.
"straight" means one D3D12 node = one encoder, every attachment Load/Store, and a linear wait chain.

| scene | nodes | encoders straight / plan / reorder | waits straight / plan / reorder | tile MB straight / plan / reorder | est. µs M2 Pro straight / plan / reorder | est. µs M5 Max (hot model) straight / plan / reorder |
|---|---|---|---|---|---|---|
| canyonnat | 342 | 305 / 184 / 170 | 304 / 214 / 200 | 5503 / 2282 / 1688 | 8965 / 4990 / 4295 | 3530 / 1786 / 1560 |
| canyonfsr | 359 | 327 / 189 / 172 | 326 / 222 / 205 | 3718 / 1714 / 1118 | 7922 / 4661 / 3914 | 3225 / 1683 / 1441 |
| menufsr   | 343 | 304 / 185 / 168 | 303 / 213 / 196 | 3737 / 1701 / 1106 | 7618 / 4537 / 3790 | 3025 / 1632 / 1390 |
| nightfsr  | 364 | 332 / 185 / 178 | 331 / 220 / 213 | 3541 / 1470 / 1327 | 7815 / 4403 / 4175 | 3274 / 1617 / 1544 |
| oasisfsr  | 371 | 339 / 200 / 180 | 338 / 231 / 211 | 3574 / 1922 / 1234 | 7999 / 4984 / 4115 | 3267 / 1784 / 1503 |
| ridegrass | 475 | 438 / 198 / 180 | 437 / 232 / 212 | 5111 / 2839 / 2126 | 10417 / 5794 / 4930 | 4727 / 2111 / 1828 |

`ridegrass` (2026-12-04, captured on the Windows PC with an RX 6700 XT; planner built with llvm-mingw, numbers from the M2 Pro / M5 Max cost models): daytime grassland near Meridian, Aloy riding an overridden Lancehorn while a hostile machine charges (combat state, dense grass, no FSR). It is the heaviest stream so far: 475 nodes, and **114 copy-queue operations** (streaming while riding; canyonnat has 7) plus 125 compute nodes. Most of the copies batch away (copy encoders 114 → 4). The plan still lands at the same ~180 encoders as the other scenes, with 0 dependency violations.

### Reading the results
- **Fewer encoders than D3DMetal.** The plan uses ~185 encoders and reorder ~170. D3DMetal's captured chain is
  206–216. Most of the gain comes from compute: about 105 compute nodes collapse into about 25 encoders, at roughly
  45 in-encoder barriers. Clear folding removes 16–24 clear encoders.
- **Render merging is limited.** Only ~8 render encoders in canyonnat hold more than one node, for example the
  17-node G-buffer and the 6-node shadow cascades. HZD uses a different target set for nearly every pass, so 147 of
  167 render nodes still get their own encoder. Merging only pays off with reordering, and even then it adds just
  ~15 merges per frame.
- **Tile traffic is the largest saving.** Load/store inference plus reorder cut 55–70% of attachment bytes
  (canyonnat: 5.5 GB/s-equivalent → 1.7 GB per frame at native resolution). The bandwidth is a lower bound, measured
  on compressible content.
- **Waits.** Straight mode needs a full chain of ~305 waits. The plan needs ~215, and most of them (~175) are
  fragment-stage waits, which let vertex work overlap the producer's tail.
- **Overall**: an estimated 3–4.7 ms per frame saved over the straight layer on the M2 Pro, and ~1.7 ms on the M5 Max with its hot numbers (cheaper encoders and twice the bandwidth).
  The saving over D3DMetal is smaller, because it already merges some passes; PR #3 puts the HZD merge payoff at about
  0.5–1 ms.

### Limits
- The input is PIX-derived and has no per-draw data: a node's draws are assumed to share its attachments and stages.
- No MSAA resolve, no tiled resources, no split barriers. Memoryless candidates are counted but not applied.
- The cost model is fitted on microbenchmarks (PR #2): the absolute µs are rough and the ratios between modes are
  more reliable.
- Reorder is greedy and passes no producer, so it is always legal but misses some merges.

## Where the remaining render encoders come from (2026-12-04)
After reorder there are still ~130 render encoders per frame. Adjacent render pairs in canyonnat, by why they stay apart:

| reason | pairs |
|---|---|
| the next pass samples (SRV, pixel shader) a target the previous pass rendered | 80 |
| disjoint attachment sets | 55 |
| same attachments (merged when legal) | 26 |
| partly overlapping attachments | 4 |
| a queue op in between | 2 |

The frames use 91–100 distinct attachment sets for 164–180 render nodes. So even unlimited reordering can't go below
~95 render encoders. The plan is within ~35–40 of that bound.

**The bigger remaining lever is tile fusion.** In 53–63 pairs per frame, the next pass has 1–2 draws, its targets have
the same size, and it samples what the previous pass just rendered. If its pixel shader reads that texture only at its
own pixel (typical for tonemap, compositing, upsampling at 1:1, colour grading), both passes can run in one render pass:
the second reads the first's output from tile memory (framebuffer fetch, `[[color(n)]]`). That saves a store and a load
of the target (30–110 µs per split on the M2 Pro). If it samples neighbours (blur, SSAO, temporal reprojection), the
split is required.

The pairs come from only **22 distinct pixel shaders**, listed in `research/data/tile_fusion_candidates.csv`
(scene, passes, sampled resource, format, size, shader keys, PSO). The next step is to classify those 22 shaders from
their DXIL: own-pixel `Load`/`Sample` vs neighbourhood or offset sampling. That tells the planner which pairs may fuse,
and the shader converter what it must rewrite (texture read → `[[color(n)]]` input).

## Tile fusion: shader classification (2026-12-04, Windows PC, static analysis)

The 292 candidate pairs in `research/data/tile_fusion_candidates.csv` (pass B draws 1–2 full-screen triangles at pass A's size
and samples pass A's target; the SRV mip equals the mip A rendered in every pair) come from 22 pass-B pixel shaders. Each was
disassembled (`dxc -dumpbin` for 18 DXIL, `fxc -dumpbin` for 4 DXBC). Its texture reads were classified by tracing the
coordinate operands back to shader inputs (`tools/tile_fusion/classify_ps.py`; the 4 DXBC shaders by hand). Per shader:
`research/data/tile_fusion_shaders.csv`.

| verdict | shaders | pairs | canyonfsr | canyonnat | menufsr | nightfsr | oasisfsr |
|---|---|---|---|---|---|---|---|
| OWN_PIXEL (fusable) | 3 | **24** | 5 | 5 | 5 | 5 | 4 |
| UNSURE (depends on which register sampled_res is bound to) | 5 | 25 | 5 | 5 | 5 | 5 | 5 |
| NEIGHBOURHOOD | 14 | 243 | 49 | 49 | 43 | 53 | 49 |

- **Most pairs are not fusable.** The two biggest groups are blur/downsample kernels: `888bf834` (100 pairs, a 4-tap loop with
  cbuffer offsets) and `46438af9` (50 pairs, 7 taps with clamped UV math). `ed2eaa96` and `a9149e61` (44 pairs) also render into
  the resource they sample (another subresource; not checked which), with UV math and offsets.
- OWN_PIXEL: `acfdcfda` (Load at SV_Position) is certain. `e0fcd9a3` (sample at the unmodified TEXCOORD) and `6478f05e` (Load at
  `ftoi(TEXCOORD)`) are fullscreen copy/modulate shaders whose VS (`111eacb0`) passes the vertex-buffer UV through. They are 1:1 if
  the VB UVs span the target exactly, which the same-size full-screen draw suggests, but the VB contents weren't checked.
- UNSURE: `49ecf11b`, `e662637a`, `8ea64790`, `648d7a75`, `048555f9` read some SRVs at their own pixel and others with UV math.
  deps.json doesn't record which register pass A's target is bound to, so they can't be resolved statically. At run time the
  layer knows the bindings, so classify per (shader, SRV register) when the pipeline is created and decide fusion per draw.
- Conservative: any arithmetic on the UV counts as NEIGHBOURHOOD, even a scale and bias that could be 1:1. No shader in
  the set writes depth. `c0167d4d` (3 pairs) uses discard.
- Upper bound for the gain: 24 to 49 pairs per 5 frames (≈5–10 per frame), at 30–110 µs each on the M2 Pro. That's ~0.15–1 ms per
  frame, not the 53–63 pairs per frame the candidate list suggested.
