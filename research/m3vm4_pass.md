<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Classic Metal vs Metal 4: render passes and attachments (m3vm4, topic `pass`)

**Question.** On the M2 Pro (Apple8), both Metal 4 stacks (M4DX, D3DMetal 4.0b3) do ~22 % more GPU work (Mcycles) per
HZD frame than D3DMetal 3.0 (classic Metal). Do render passes and their attachments cost more GPU time with
`MTL4RenderPassDescriptor` encoders than with classic `MTLRenderPassDescriptor` encoders, for the same passes?

Machines:
- **M2 Pro 16-core GPU (Apple8), 32 GB, macOS 27.0.1**
- **M5 Max 40-core GPU, macOS 27.2.1** (control column)

Tool: `bench/passbench.m` (build and run lines at its top). Raw data: `bench/results/{m2pro,m5max}-2026-12-07-passbench-{ff,bar}.csv`.

## Short answer

- **No. With the same synchronisation, MTL4 passes cost the same as classic passes or less, on both GPUs.**
  - M5 Max: every pass and attachment case is within ±0.5 % (ratio 0.995–1.005), except where MTL4 is cheaper.
  - M2 Pro: MTL4 is 0–40 % cheaper in most cases. The cheaper cases are DontCare stores, depth-only clears, single-RT
    load/store, and passes with occlusion queries. Classic pays ~8 µs per pass for a visibility buffer on both GPUs.
- **The M2 Pro has a small MTL4 extra cost in a few pass shapes that the M5 Max doesn't have.** It is +1–2 µs per pass
  (+3–6 %), and every one of the 9 rounds shows it. The shapes:
  - 4× MSAA Clear → MultisampleResolve (+4 %), and the same with memoryless MSAA (+6 %);
  - 4×RGBA16F+D32 Clear/DontCare passes, private or memoryless (+3 %);
  - 22 load/store G-buffer passes (+1.4 %).

  It is too small to explain a 22 % frame gap.
- **What does make MTL4 passes slower is the queue barrier at the start of a pass when its before-stages include
  Vertex.** `barrierAfterQueueStages:Fragment beforeStages:Vertex|Fragment` costs ~6.5 µs per pass on the M2 Pro and
  ~5.3 µs on the M5 Max. That is **~9 kcycles per barrier on both GPUs**, so it isn't specific to Apple8.
  - The same barrier narrowed to Fragment → Fragment costs nothing on either GPU. It costs the same as no barrier, and
    classic's automatic hazard tracking of attachments costs the same too.
  - Without any barrier, MTL4 rendered the 22-pass G-buffer **wrongly** on the M5 Max (race), so the F→F barrier is
    needed. It's free.
  - M4DX already narrows render-target reuse to F→F (`Sync::pass`, `narrow_stages`). Its UAV and SRV transition
    barriers still include geometry stages. Their cost belongs to the sync topic.
- **Suspend/resume = classic parallel render encoder = one encoder** for the 22-list G-buffer on both GPUs. On the
  M2 Pro, 22 separate load/store passes cost ~7× more: 1000 vs 141 µs.
- **Control: `MTLTextureUsagePixelFormatView` costs the same in both APIs.** It costs a lot on RGBA16F targets: tile
  load/store +65–70 %, and +68 % for the mixed G-buffer on the M2 Pro (+31 % on the M5 Max). It doesn't cost anything
  on RGBA8. **M4DX sets PixelFormatView on every texture** (`device.rs`, texture creation). This is an API-independent
  lead (below).
- **Could M4DX adopt a classic API?** On Apple8 there is no classic pass or attachment API that is cheaper here, so
  there's nothing to adopt. Mixing is possible if it's ever needed:
  - Classic-made pipeline states work in MTL4 encoders: every MTL4 arm here uses them, and M4DX's `pso_cache` already does.
  - A classic queue and an MTL4 queue can share one frame. The bench's `mix` test orders a classic pass and an MTL4
    pass with an `MTLSharedEvent`, in both directions, and gets correct results. Its cost wasn't measured.

## Key table (M2 Pro vs M5 Max, same sync in both arms unless noted)

16 passes per frame at 1920×1080 unless noted. GPU µs per frame are medians. Mcycles = µs × MHz / 10⁶. Clocks were
1398 MHz (M2 Pro) and 1620 MHz (M5 Max) in every block. Ratio = MTL4 / classic Mcycles. "bar" = the MTL4 arm puts
`barrierAfterQueueStages:Fragment beforeStages:Vertex|Fragment` before every pass but the first; classic is unchanged.

| case | M2 classic µs | M2 MTL4 µs | **M2 ratio** | M5 classic µs | M5 MTL4 µs | M5 ratio |
|---|---|---|---|---|---|---|
| RGBA16F load/store | 456.0 | 408.7 | **0.897** | 149.2 | 149.0 | 0.999 |
| RGBA16F clear/dontcare | 442.3 | 320.4 | **0.720** | 112.0 | 106.2 | 0.944 |
| RGBA16F load/store, MTL4 **bar** | 457.1 | 506.7 | **1.104** | 148.3 | 227.2 | 1.533 |
| 4× MSAA RGBA16F+D32 clear/resolve | 501.1 | 523.3 | **1.039** | 194.1 | 194.1 | 1.000 |
| 4× MSAA memoryless clear/resolve | 515.3 | 548.4 | **1.051** | 185.6 | 185.6 | 0.999 |
| 4× MSAA load/store (last resolves) | 2852.3 | 2852.4 | **1.000** | 883.5 | 883.3 | 0.999 |
| D32 only clear/store | 435.6 | 294.8 | **0.675** | 116.2 | 114.2 | 0.979 |
| RGBA16F+D32S8 load/store | 1187.3 | 1190.9 | **1.002** | 381.2 | 380.9 | 0.999 |
| G-buffer (4 RT + D32S8), 512 draws, 1 pass | 144.4 | 140.9 | **0.977** | 78.4 | 78.0 | 0.995 |
| G-buffer, 22 lists: MTL4 suspend/resume vs classic parallel encoder | 144.4 | 141.0 | **0.978** | 64.6 | 64.4 | 0.997 |
| G-buffer, 22 load/store passes, 1 CB | 987.9 | 1002.9 | **1.014** | 387.0 | 386.7 | 1.000 |
| G-buffer, 22 load/store passes, 22 CBs | 974.0 | 978.4 | **1.005** | 573.0 | 388.7 | 0.679 |
| G-buffer, 22 passes, MTL4 **bar** | 991.0 | 1116.7 | **1.125** | 387.1 | 486.6 | 1.258 |
| 4×RGBA16F+D32 memoryless clear/dontcare (+RGBA8 out) | 534.7 | 553.9 | **1.037** | 199.4 | 199.5 | 1.000 |
| RGBA16F load/store **+PixelFormatView** | 760.0 | 762.0 | **0.998** | 255.3 | 255.0 | 0.999 |
| G-buffer 16 passes **+PixelFormatView** | 1530.3 | 1520.7 | **0.994** | 451.9 | 452.3 | 1.005 |
| 16 passes × 32 draws, occlusion counting per draw | 735.9 | 606.4 | **0.825** | 334.2 | 209.3 | 0.626 |
| same, no occlusion | 616.5 | 606.8 | **0.983** | 208.8 | 208.9 | 1.000 |

## Method

- **One description, two encoders.** Every case is a `Case` struct. It holds:
  - the attachments: formats, sample count, memoryless, PixelFormatView;
  - the load and store actions;
  - passes per frame, draws, structure, occlusion mode and sync.

  `frameClassic` and `frameMTL4` encode it with the same textures, the same classic-made `MTLRenderPipelineState` and
  `MTLDepthStencilState`, and the same draws. The draws are full-height quads covering x ∈ [a, a+0.9]
  (`vs_cover`), or 1/64-screen cells for the G-buffer and occlusion cases (`vs_grid`). The fragment shader writes a
  gradient, or noise in the incompressible PFV cases, that depends on the draw.
- **Action rules:**
  - The first pass of a frame turns Load into Clear.
  - The last pass always stores: Store, or StoreAndMultisampleResolve / MultisampleResolve for MSAA.
  - Depth uses LessEqual, or Always when the load action is DontCare.
  - D32S8 also binds the stencil attachment, with op Replace.
- **Sync, as a per-case or global `--sync`.**
  - `ff`: classic keeps its default tracked textures; MTL4 puts `barrierAfterQueueStages:Fragment beforeStages:Fragment` before every pass but the first.
  - `bar`: the same, but the MTL4 barrier's before-stages are Vertex|Fragment (encbench's "queue barrier").
  - `none`: classic textures are `Untracked`; MTL4 has no barrier.

  Classic times match across `ff`, `bar` and `none`, so classic attachment tracking costs nothing here.
- **Structures:**
  - N passes in one command buffer.
  - The same draws merged into one pass.
  - The 22-list G-buffer:
    - MTL4: one pass suspended/resumed across 22 command buffers in one commit;
    - classic: an `MTLParallelRenderCommandEncoder` with 22 sub-encoders.
  - 22 passes in 22 command buffers: classic commits them in order; MTL4 commits them in one call.
- **Timing:**
  - Classic: first command buffer's `GPUStartTime` to the last one's `GPUEndTime`.
  - MTL4: `MTL4CommitFeedback` `GPUStartTime`/`GPUEndTime`.
  - Every frame runs alone (the CPU waits for it). Before it, ~2 ms of ALU heater runs on the same queue, gated by an
    `MTLSharedEvent`: encode-level wait for classic, queue wait for MTL4. So the clock stays at its top step and
    nothing overlaps the frame (encbench `--heat`).
  - Per case: 3 warm-up frames per arm, then 9 rounds of ABBA blocks of 6 frames. The order is reversed on odd rounds.
  - IOReport's GPU clock (`bench/gpufreq.h`) is read per block. Rounds whose arms differ by > 10 % in clock would be
    dropped; none were, and every block ran at the top clock.
  - Reported: medians over rounds of each arm's per-round median.
- **Timing control.**
  - The same 0.5 ms ALU dispatch measures 502.4 vs 502.2 µs (M2 Pro) and 501.3 vs 501.0 µs (M5 Max) in the two
    arms, so both clocks agree.
  - A 64×64 single pass measures ~1–2 µs more in classic: a per-commit constant, probably the encoded event wait. It
    doesn't scale with passes.
- **Correctness.**
  - Per case, each arm renders one frame into targets prefilled with a garbage clear. Then every defined output is
    read back and hashed (FNV-1a): every stored colour attachment, every resolve target, the depth and stencil planes
    (blit `DepthFromDepthStencil` / `StencilFromDepthStencil`), and the visibility buffer.
  - DontCare-defined regions are left out: only the last pass's coverage x ∈ [0.12, 0.88] is hashed there.
  - The arms must hash equal, and differently from the prefill. Every case passed on both machines.
  - The racy `none` cases are compared with a synchronised MTL4 frame instead. On the M5 Max the unsynchronised MTL4
    G-buffer was wrong; the classic untracked one was right.
- Runs: two full runs per machine (`--sync ff` and `--sync bar`, `--rounds 9 --reps 6`), with the GPU lock held and on
  AC power. No vkd3d or replay ran on the M5 Max during them.

## Findings in detail

1. **Per-pass cost with matched sync.** Marginal cost per extra pass = (N passes − merged) / 15, for RGBA16F
   load/store full-screen passes:
   - M2 Pro: classic 25.3 µs, MTL4 22.4 µs.
   - M5 Max: 6.5 µs in both arms.

   For the 4 RT + D32S8 G-buffer (22 passes vs 1):
   - M2 Pro: classic 40.2 µs, MTL4 41.0 µs per pass.
   - M5 Max: 14.7 µs in both arms.

   The attachments' tile load/store dominates these costs, and the API doesn't change it.
2. **Load and store actions.**
   - On the M2 Pro, MTL4 saves ~90 µs per 16 passes with a DontCare store (409 → 320 µs). Classic saves almost
     nothing (456 → 442 µs).
   - A depth-only Clear/Store or Clear/DontCare pass costs 32–40 % less in MTL4 on the M2 Pro (436 → 295, 424 → 253 µs).
   - On the M5 Max the arms are equal, except DontCare stores (−6 %) and depth Clear/DontCare (−30 %).
   - Load/Store, MSAA Store, and depth/stencil Load/Store are equal on both GPUs (≤ 0.6 %).
3. **MSAA and memoryless.**
   - Classic and MTL4 are equal for 4× MSAA with Store, StoreAndMultisampleResolve, and Load/Store.
   - The M2 Pro shows a consistent MTL4 extra on Clear → MultisampleResolve passes: +22 µs per 16 passes (+4 %), and
     +33 µs (+6 %) with memoryless MSAA.
   - The same holds for the 4×RGBA16F+D32 Clear/DontCare pass with an RGBA8 output: +19 µs (+3 %), private or memoryless.
   - Each of the 9 rounds is positive (M2 ff CSV, R rows). The M5 Max shows none of it.
   - Memoryless saves the same in both APIs: 650 → 535 µs classic and 669 → 554 µs MTL4 on the M2 Pro.
4. **Barriers at pass start.** `bar` − `ff`, per barrier:
   - M2 Pro: 6.5 µs (RGBA16F), 5.2 µs (G-buffer), 9.0 µs (4× MSAA clear/resolve).
   - M5 Max: 5.3 µs, 4.7 µs and 6.2 µs.

   In cycles they're the same (~7–13 kcycles), and classic has no equivalent cost. A Fragment → Fragment barrier
   measures the same as no barrier on both GPUs. The cost is the before-Vertex part: the next pass's vertex and tiling
   work can't overlap the previous pass's fragment work.
5. **Parallel recording.**
   - Suspend/resume (MTL4) and the parallel render encoder (classic) both cost the same as one encoder, on both GPUs.
   - On the M5 Max this case measured 64–78 µs depending on the process (both arms 64 µs in one run; classic 65 vs
     MTL4 78 in the other). The single encoder measured 78 µs both times. Treat it as a bimodal state, not an API difference.
   - Committing 22 command buffers: MTL4's single commit costs the same as one command buffer. On the M5 Max, classic
     costs +110–190 µs per frame for 22 separate command buffers; on the M2 Pro it costs nothing.
6. **Occlusion.**
   - With a visibility buffer and per-draw `Counting` (Reset or Accumulate), classic takes +120 µs per 16 passes on
     the M2 Pro and +125 µs on the M5 Max (~8 µs per pass).
   - MTL4 takes +0 µs with an F→F barrier.
   - With the `bar` barrier, MTL4 is already paying a similar per-pass wait, and the two arms match (ratio 1.01).
   - Classic appears to serialise passes that write a visibility buffer. MTL4 doesn't.
7. **PixelFormatView (control).** The cost is identical in both arms, as expected (PixelFormatView disables lossless
   compression):

   | case | M2 Pro | M5 Max |
   |---|---|---|
   | RGBA16F load/store, gradient | 455 → 760 µs (+67 %) | 149 → 255 µs (+72 %) |
   | RGBA16F load/store, noise | +28 % | +42 % |
   | RGBA8, gradient or noise | no change (≤ +4 %) | no change |
   | Mixed G-buffer, 16 passes | 912 → 1530 µs (+68 %) | 344 → 452 µs (+31 %) |

## What M4DX could do

- **Nothing to take from classic in the pass/attachment path on Apple8.** MTL4 is equal or cheaper. The small MSAA
  resolve and memoryless extras (+1–2 µs per pass) aren't worth a classic queue: its cross-queue event costs more than
  that.
- **Keep suspend/resume for parallel lists, and keep F→F barriers for render-target reuse.** Both are already in M4DX.
- **Before-Vertex queue barriers at pass start cost ~9 kcycles each on both GPUs.** HZD has ~229 consumer barriers
  per frame (`research/barrier_sources.md`), many with geometry stages from UAV/SRV states. Hand this to the sync
  topic: it isn't Apple8-specific in this bench, but frames with heavier vertex work may drain longer.
- **Lead, API-independent: PixelFormatView on every texture.**
  - D3D12 only needs different-format views for typeless resources, plus the casting rules.
  - An A/B that drops PixelFormatView for typed render targets (keeping it for typeless and castable ones) would show
    whether HZD's RGBA16F/G-buffer targets lose lossless compression today. This bench predicts up to +68 % GPU time
    on passes over those targets on the M2 Pro.
  - Whether D3DMetal sets the flag is unknown: we don't look inside it.

## Full results

ff = matched sync (MTL4 F→F barrier, classic tracked); bar = MTL4 Vertex|Fragment barrier; none = neither (racy).

#### sync=ff

| group | case | sync | M2 classic µs | M2 MTL4 µs | M2 Mcycles classic → MTL4 | **M2 ratio** | M5 classic µs | M5 MTL4 µs | M5 Mcycles classic → MTL4 | M5 ratio | check |
|---|---|---|---|---|---|---|---|---|---|---|---|
| ctl | compute ALU dispatch (timing parity) | ff | 502.4 | 502.2 | 0.702 → 0.702 | **1.000** | 501.3 | 501.0 | 0.812 → 0.812 | 1.000 | OK |
| ctl | 1 pass 64x64 rgba8 clear/dontcare | ff | 8.7 | 6.7 | 0.012 → 0.009 | **0.758** | 7.0 | 6.1 | 0.011 → 0.010 | 0.875 | OK |
| ls | rgba16f merged: 1 pass, N draws | ff | 76.4 | 72.8 | 0.107 → 0.102 | **0.953** | 50.9 | 50.9 | 0.083 → 0.082 | 0.995 | OK |
| ls | rgba16f N passes load/store | ff | 456.0 | 408.7 | 0.637 → 0.571 | **0.897** | 149.2 | 149.0 | 0.242 → 0.241 | 0.999 | OK |
| ls | rgba16f N passes load/store | none | 460.1 | 408.6 | 0.643 → 0.571 | **0.889** | 149.2 | 149.0 | 0.242 → 0.241 | 0.999 | OK |
| ls | rgba16f N passes clear/store | ff | 467.4 | 437.1 | 0.653 → 0.611 | **0.937** | 159.9 | 159.4 | 0.259 → 0.258 | 0.997 | OK |
| ls | rgba16f N passes dontcare/store | ff | 458.7 | 405.3 | 0.641 → 0.567 | **0.881** | 147.1 | 146.8 | 0.238 → 0.238 | 0.998 | OK |
| ls | rgba16f N passes load/dontcare | ff | 435.3 | 319.0 | 0.609 → 0.446 | **0.730** | 113.7 | 105.9 | 0.184 → 0.172 | 0.932 | OK |
| ls | rgba16f N passes clear/dontcare | ff | 442.3 | 320.4 | 0.618 → 0.448 | **0.720** | 112.0 | 106.2 | 0.181 → 0.172 | 0.944 | OK |
| ls | rgba16f N passes clear/dontcare | none | 440.1 | 319.2 | 0.615 → 0.446 | **0.728** | 107.8 | 106.0 | 0.175 → 0.172 | 0.985 | OK |
| ls | rgba16f N passes dontcare/dontcare | ff | 445.9 | 317.1 | 0.623 → 0.443 | **0.713** | 109.7 | 102.6 | 0.178 → 0.166 | 0.936 | OK |
| msaa | 1x rgba16f+d32 clear/store (reference) | ff | 468.6 | 439.1 | 0.655 → 0.614 | **0.936** | 179.4 | 179.0 | 0.291 → 0.290 | 0.998 | OK |
| msaa | 4x rgba16f+d32 clear/resolve | ff | 501.1 | 523.3 | 0.701 → 0.732 | **1.039** | 194.1 | 194.1 | 0.314 → 0.314 | 1.000 | OK |
| msaa | 4x rgba16f+d32 clear/store+resolve | ff | 1964.0 | 1966.6 | 2.746 → 2.749 | **1.006** | 700.0 | 699.7 | 1.134 → 1.133 | 1.000 | OK |
| msaa | 4x rgba16f+d32 load/store (last resolves) | ff | 2852.3 | 2852.4 | 3.988 → 3.988 | **1.000** | 883.5 | 883.3 | 1.431 → 1.431 | 0.999 | OK |
| msaa | 4x rgba16f+d32 memoryless clear/resolve | ff | 515.3 | 548.4 | 0.720 → 0.767 | **1.051** | 185.6 | 185.6 | 0.301 → 0.301 | 0.999 | OK |
| ds | d32 only load/store | ff | 980.7 | 985.1 | 1.371 → 1.377 | **1.005** | 318.6 | 318.5 | 0.516 → 0.516 | 0.998 | OK |
| ds | d32 only clear/store | ff | 435.6 | 294.8 | 0.609 → 0.412 | **0.675** | 116.2 | 114.2 | 0.188 → 0.185 | 0.979 | OK |
| ds | d32 only clear/dontcare | ff | 423.8 | 253.3 | 0.593 → 0.354 | **0.597** | 99.7 | 70.4 | 0.162 → 0.114 | 0.706 | OK |
| ds | rgba16f+d32 load/store | ff | 996.4 | 999.0 | 1.393 → 1.397 | **1.000** | 323.4 | 323.4 | 0.524 → 0.524 | 1.000 | OK |
| ds | rgba16f+d32s8 clear/store | ff | 463.4 | 435.9 | 0.648 → 0.609 | **0.935** | 178.5 | 178.4 | 0.289 → 0.289 | 0.999 | OK |
| ds | rgba16f+d32s8 load/store | ff | 1187.3 | 1190.9 | 1.660 → 1.665 | **1.002** | 381.2 | 380.9 | 0.618 → 0.617 | 0.999 | OK |
| gbuf | merged: 1 pass 512 draws | ff | 144.4 | 140.9 | 0.202 → 0.197 | **0.977** | 78.4 | 78.0 | 0.127 → 0.126 | 0.995 | OK |
| gbuf | 16 passes load/store | ff | 911.7 | 913.4 | 1.275 → 1.277 | **1.000** | 343.9 | 343.7 | 0.557 → 0.557 | 1.000 | OK |
| gbuf | 22 lists: MTL4 suspend/resume 22 CBs; classic parallel encoder 22 subs | ff | 144.4 | 141.0 | 0.202 → 0.197 | **0.978** | 64.6 | 64.4 | 0.105 → 0.104 | 0.997 | OK |
| gbuf | 22 passes load/store, 1 CB | ff | 987.9 | 1002.9 | 1.381 → 1.402 | **1.014** | 387.0 | 386.7 | 0.626 → 0.626 | 1.000 | OK |
| gbuf | 22 passes load/store, 22 CBs | ff | 974.0 | 978.4 | 1.361 → 1.368 | **1.005** | 573.0 | 388.7 | 0.928 → 0.630 | 0.679 | OK |
| gbuf | 22 passes load/store, 1 CB | none | 988.9 | 1002.5 | 1.380 → 1.398 | **1.017** | 349.0 | 349.0 | 0.565 → 0.565 | 1.000 | M2 OK, M5 RACE(mtl4 wrong) |
| mless | 4x rgba16f+d32 private clear/dontcare (+rgba8 out) | ff | 650.1 | 669.1 | 0.909 → 0.935 | **1.033** | 240.9 | 240.4 | 0.390 → 0.389 | 0.997 | OK |
| mless | 4x rgba16f+d32 memoryless clear/dontcare (+rgba8 out) | ff | 534.7 | 553.9 | 0.748 → 0.774 | **1.037** | 199.4 | 199.5 | 0.323 → 0.323 | 1.000 | OK |
| pfv | rgba8 load/store gradient | ff | 449.9 | 410.3 | 0.629 → 0.574 | **0.905** | 148.9 | 148.9 | 0.241 → 0.241 | 1.000 | OK |
| pfv | rgba16f load/store gradient | ff | 455.0 | 410.6 | 0.636 → 0.574 | **0.903** | 148.5 | 148.4 | 0.240 → 0.240 | 0.999 | OK |
| pfv | rgba8 load/store gradient +PFV | ff | 462.3 | 427.4 | 0.646 → 0.598 | **0.927** | 149.0 | 149.0 | 0.241 → 0.241 | 0.999 | OK |
| pfv | rgba16f load/store gradient +PFV | ff | 760.0 | 762.0 | 1.062 → 1.065 | **0.998** | 255.3 | 255.0 | 0.414 → 0.413 | 0.999 | OK |
| pfv | rgba8 load/store noise | ff | 595.8 | 604.7 | 0.833 → 0.845 | **1.012** | 151.5 | 151.4 | 0.245 → 0.245 | 0.999 | OK |
| pfv | rgba16f load/store noise | ff | 597.7 | 607.4 | 0.836 → 0.849 | **1.015** | 180.9 | 180.6 | 0.293 → 0.292 | 0.998 | OK |
| pfv | rgba8 load/store noise +PFV | ff | 593.7 | 603.6 | 0.830 → 0.844 | **1.011** | 151.0 | 151.0 | 0.245 → 0.245 | 0.999 | OK |
| pfv | rgba16f load/store noise +PFV | ff | 767.6 | 764.2 | 1.073 → 1.068 | **0.994** | 256.1 | 256.1 | 0.415 → 0.415 | 1.001 | OK |
| pfv | gbuf 16 passes load/store +PFV | ff | 1530.3 | 1520.7 | 2.139 → 2.126 | **0.994** | 451.9 | 452.3 | 0.732 → 0.733 | 1.005 | OK |
| occ | rgba16f+d32 N passes x 32 draws, occlusion none | ff | 616.5 | 606.8 | 0.861 → 0.848 | **0.983** | 208.8 | 208.9 | 0.338 → 0.338 | 1.000 | OK |
| occ | rgba16f+d32 N passes x 32 draws, occlusion counting, reset | ff | 735.9 | 606.4 | 1.029 → 0.848 | **0.825** | 334.2 | 209.3 | 0.541 → 0.339 | 0.626 | OK |
| occ | rgba16f+d32 N passes x 32 draws, occlusion counting, accumulate | ff | 735.7 | 607.2 | 1.028 → 0.849 | **0.824** | 326.9 | 210.2 | 0.528 → 0.341 | 0.648 | OK |

clocks M2 [1398] MHz, M5 [1620] MHz, kept rounds ['9/9']

#### sync=bar

| group | case | sync | M2 classic µs | M2 MTL4 µs | M2 Mcycles classic → MTL4 | **M2 ratio** | M5 classic µs | M5 MTL4 µs | M5 Mcycles classic → MTL4 | M5 ratio | check |
|---|---|---|---|---|---|---|---|---|---|---|---|
| ctl | compute ALU dispatch (timing parity) | bar | 502.5 | 502.1 | 0.703 → 0.702 | **0.999** | 502.0 | 501.8 | 0.813 → 0.813 | 1.000 | OK |
| ctl | 1 pass 64x64 rgba8 clear/dontcare | bar | 8.0 | 6.6 | 0.011 → 0.009 | **0.833** | 7.0 | 6.2 | 0.011 → 0.010 | 0.892 | OK |
| ls | rgba16f merged: 1 pass, N draws | bar | 76.0 | 73.0 | 0.106 → 0.102 | **0.962** | 50.6 | 50.7 | 0.082 → 0.082 | 1.002 | OK |
| ls | rgba16f N passes load/store | bar | 457.1 | 506.7 | 0.639 → 0.708 | **1.104** | 148.3 | 227.2 | 0.240 → 0.368 | 1.533 | OK |
| ls | rgba16f N passes load/store | none | 462.5 | 408.4 | 0.647 → 0.571 | **0.885** | 148.2 | 148.3 | 0.240 → 0.240 | 1.000 | OK |
| ls | rgba16f N passes load/store | ff | 458.3 | 408.8 | 0.641 → 0.572 | **0.891** | 148.6 | 148.3 | 0.241 → 0.240 | 0.998 | OK |
| ls | rgba16f N passes clear/store | bar | 465.5 | 536.9 | 0.651 → 0.748 | **1.149** | 158.9 | 238.4 | 0.257 → 0.386 | 1.500 | OK |
| ls | rgba16f N passes dontcare/store | bar | 461.7 | 502.8 | 0.645 → 0.703 | **1.090** | 146.5 | 225.5 | 0.237 → 0.365 | 1.541 | OK |
| ls | rgba16f N passes load/dontcare | bar | 440.8 | 397.0 | 0.616 → 0.555 | **0.900** | 109.2 | 174.8 | 0.177 → 0.283 | 1.580 | OK |
| ls | rgba16f N passes clear/dontcare | bar | 442.4 | 401.2 | 0.618 → 0.561 | **0.908** | 111.2 | 175.3 | 0.180 → 0.284 | 1.581 | OK |
| ls | rgba16f N passes clear/dontcare | none | 442.4 | 318.2 | 0.619 → 0.445 | **0.721** | 111.5 | 104.9 | 0.181 → 0.170 | 0.936 | OK |
| ls | rgba16f N passes clear/dontcare | ff | 443.9 | 319.4 | 0.621 → 0.447 | **0.724** | 110.8 | 105.0 | 0.179 → 0.170 | 0.948 | OK |
| ls | rgba16f N passes dontcare/dontcare | bar | 438.9 | 397.4 | 0.614 → 0.556 | **0.906** | 112.5 | 170.5 | 0.182 → 0.276 | 1.520 | OK |
| msaa | 1x rgba16f+d32 clear/store (reference) | bar | 469.0 | 535.5 | 0.656 → 0.749 | **1.142** | 178.1 | 238.6 | 0.288 → 0.387 | 1.339 | OK |
| msaa | 4x rgba16f+d32 clear/resolve | bar | 509.3 | 658.1 | 0.712 → 0.920 | **1.292** | 194.1 | 287.0 | 0.314 → 0.465 | 1.478 | OK |
| msaa | 4x rgba16f+d32 clear/store+resolve | bar | 1957.3 | 2081.2 | 2.736 → 2.909 | **1.064** | 700.1 | 780.3 | 1.134 → 1.264 | 1.115 | OK |
| msaa | 4x rgba16f+d32 load/store (last resolves) | bar | 2853.2 | 2977.3 | 3.988 → 4.162 | **1.044** | 882.7 | 963.3 | 1.430 → 1.561 | 1.092 | OK |
| msaa | 4x rgba16f+d32 memoryless clear/resolve | bar | 560.3 | 624.5 | 0.783 → 0.873 | **1.111** | 185.8 | 279.2 | 0.301 → 0.452 | 1.503 | OK |
| ds | d32 only load/store | bar | 979.9 | 1079.9 | 1.370 → 1.510 | **1.101** | 319.0 | 381.7 | 0.517 → 0.618 | 1.197 | OK |
| ds | d32 only clear/store | bar | 441.4 | 364.2 | 0.617 → 0.509 | **0.831** | 116.7 | 177.6 | 0.189 → 0.288 | 1.523 | OK |
| ds | d32 only clear/dontcare | bar | 426.5 | 279.9 | 0.596 → 0.391 | **0.652** | 104.1 | 133.5 | 0.169 → 0.216 | 1.277 | OK |
| ds | rgba16f+d32 load/store | bar | 998.0 | 1086.9 | 1.395 → 1.520 | **1.089** | 325.8 | 387.2 | 0.528 → 0.627 | 1.188 | OK |
| ds | rgba16f+d32s8 clear/store | bar | 470.1 | 533.0 | 0.657 → 0.745 | **1.133** | 179.4 | 240.3 | 0.291 → 0.389 | 1.339 | OK |
| ds | rgba16f+d32s8 load/store | bar | 1193.2 | 1280.6 | 1.668 → 1.790 | **1.075** | 383.6 | 444.8 | 0.621 → 0.721 | 1.159 | OK |
| gbuf | merged: 1 pass 512 draws | bar | 144.5 | 141.3 | 0.202 → 0.198 | **0.979** | 78.5 | 78.2 | 0.127 → 0.127 | 0.997 | OK |
| gbuf | 16 passes load/store | bar | 910.5 | 1026.2 | 1.273 → 1.435 | **1.124** | 344.0 | 454.1 | 0.557 → 0.736 | 1.320 | OK |
| gbuf | 22 lists: MTL4 suspend/resume 22 CBs; classic parallel encoder 22 subs | bar | 144.4 | 141.3 | 0.202 → 0.198 | **0.979** | 64.9 | 78.4 | 0.105 → 0.127 | 1.209 | OK |
| gbuf | 22 passes load/store, 1 CB | bar | 991.0 | 1116.7 | 1.385 → 1.561 | **1.125** | 387.1 | 486.6 | 0.627 → 0.788 | 1.258 | OK |
| gbuf | 22 passes load/store, 22 CBs | bar | 974.6 | 1121.1 | 1.362 → 1.567 | **1.151** | 495.7 | 512.3 | 0.803 → 0.830 | 1.033 | OK |
| gbuf | 22 passes load/store, 1 CB | none | 991.5 | 1007.1 | 1.386 → 1.408 | **1.017** | 348.8 | 348.9 | 0.565 → 0.565 | 1.001 | M2 OK, M5 RACE(mtl4 wrong) |
| gbuf | 22 passes load/store, 1 CB | ff | 990.9 | 1007.0 | 1.385 → 1.408 | **1.015** | 387.1 | 387.3 | 0.627 → 0.627 | 1.000 | OK |
| mless | 4x rgba16f+d32 private clear/dontcare (+rgba8 out) | bar | 640.4 | 766.5 | 0.895 → 1.072 | **1.200** | 241.7 | 324.2 | 0.392 → 0.525 | 1.340 | OK |
| mless | 4x rgba16f+d32 memoryless clear/dontcare (+rgba8 out) | bar | 535.3 | 670.7 | 0.748 → 0.938 | **1.251** | 201.6 | 283.0 | 0.327 → 0.458 | 1.404 | OK |
| pfv | rgba8 load/store gradient | bar | 455.8 | 501.4 | 0.637 → 0.701 | **1.106** | 149.5 | 229.8 | 0.242 → 0.372 | 1.538 | OK |
| pfv | rgba16f load/store gradient | bar | 456.7 | 503.5 | 0.638 → 0.704 | **1.103** | 149.2 | 229.9 | 0.242 → 0.372 | 1.540 | OK |
| pfv | rgba8 load/store gradient +PFV | bar | 462.4 | 517.9 | 0.646 → 0.724 | **1.123** | 149.8 | 230.1 | 0.243 → 0.373 | 1.536 | OK |
| pfv | rgba16f load/store gradient +PFV | bar | 751.5 | 808.2 | 1.051 → 1.125 | **1.071** | 255.6 | 335.1 | 0.414 → 0.543 | 1.312 | OK |
| pfv | rgba8 load/store noise | bar | 596.2 | 694.4 | 0.834 → 0.971 | **1.160** | 152.1 | 231.9 | 0.246 → 0.376 | 1.523 | OK |
| pfv | rgba16f load/store noise | bar | 601.5 | 698.8 | 0.841 → 0.977 | **1.160** | 183.5 | 264.0 | 0.297 → 0.428 | 1.438 | OK |
| pfv | rgba8 load/store noise +PFV | bar | 598.0 | 695.7 | 0.836 → 0.973 | **1.163** | 151.9 | 231.6 | 0.246 → 0.375 | 1.524 | OK |
| pfv | rgba16f load/store noise +PFV | bar | 750.4 | 820.9 | 1.049 → 1.148 | **1.095** | 256.8 | 336.2 | 0.416 → 0.545 | 1.308 | OK |
| pfv | gbuf 16 passes load/store +PFV | bar | 1559.5 | 1670.0 | 2.180 → 2.335 | **1.074** | 436.4 | 546.5 | 0.707 → 0.885 | 1.254 | OK |
| occ | rgba16f+d32 N passes x 32 draws, occlusion none | bar | 608.1 | 724.9 | 0.850 → 1.014 | **1.191** | 210.4 | 320.8 | 0.341 → 0.520 | 1.525 | OK |
| occ | rgba16f+d32 N passes x 32 draws, occlusion counting, reset | bar | 738.7 | 745.3 | 1.033 → 1.042 | **1.011** | 333.9 | 333.1 | 0.541 → 0.540 | 0.998 | OK |
| occ | rgba16f+d32 N passes x 32 draws, occlusion counting, accumulate | bar | 736.6 | 742.5 | 1.030 → 1.038 | **1.010** | 327.7 | 327.6 | 0.531 → 0.531 | 1.000 | OK |

clocks M2 [1398] MHz, M5 [1620] MHz, kept rounds ['9/9']
