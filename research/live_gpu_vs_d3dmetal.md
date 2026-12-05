# Live HZD GPU timeline: M4DX vs D3DMetal (Instruments, 2026-12-05)

All numbers: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**. HZD, same save, same scene, still camera.
M4DX is main b163663. D3DMetal is CrossOver 26.3's built-in backend. Each run is a 10 s `xcrun xctrace record --attach`
with the "Game Performance" template. Only Metal API-level data from Apple's trace is used: GPU intervals per channel,
encoder and command-buffer IDs, labels, present and frame tables, perf state. Nothing inside D3DMetal was looked at.

## Read this first: three caveats

1. **The trace holds only the last ~0.25 s of Metal data.** M4DX: 9.727–9.996 s, which is 18 present intervals.
   D3DMetal: 9.814–10.000 s, which is 9 present intervals. The frames are very regular, so the medians are stable, but the
   sample is small.
2. **The two runs had different GPU performance states.** For the whole window, `gpu-performance-state-intervals` says
   **M4DX: Medium**, **D3DMetal: Minimum** (both flagged "induced: Yes, due to active device conditions"; thermal state
   "Fair" in both). Every matched pass is 1.4–2.0× longer under D3DMetal, including trivial full-screen passes. The
   time-weighted median over 214 matched passes of ≥ 30 µs is **D/M = 1.65**. Most of that is clock, so raw D3DMetal
   milliseconds overstate D3DMetal's cost. Below, "normalised" means D3DMetal time ÷ 1.65. That is an estimate, not a
   measured clock ratio. **Before acting on the per-pass numbers, re-record both backends with the same fixed state**
   (Xcode → Devices → Device Conditions → GPU Performance State, or a GPU-bound scene).
3. Both drawables are 1728×1117 with the same pixel format (`metal-io-surface-access`). The trace can't show the internal
   render resolution or attachment formats. The Game Performance template records no attachment, load/store or
   sample-count data, so Q3 below matches passes by order, channel mix and duration only.

For M4DX, Instruments attributes only part of the Metal 4 GPU work to the process. About 2.2 ms of GPU work per frame in
every other frame shows up as "GPU Execution (n/a)" with no command buffer. It has M4DX's frame pattern and is counted
here as M4DX work. Per-encoder analysis uses the 8 frames where it is ≤ 0.03 ms. Metal's own `frame-number`
assignment alternates 10 ms / 2.5 ms frames for M4DX because work is committed around the present, so frames here are
GPU bursts that contain a CPU present instead.

## 1. Frame rate, GPU busy and idle per frame

| per frame (median) | M4DX | D3DMetal |
|---|---|---|
| present interval | 14.1 ms mean (~71 fps), alternating ~10.6 / ~18 ms | 18.1 ms mean (~55 fps), 12.6–23.4 ms |
| GPU busy (union of all channels) | **6.25 ms** (6.06–6.70) | **9.46 ms** (6.3–12.3; frames are pipelined) |
| GPU active share of window | 45 % (122.0 of 268.8 ms) | 51 % (95.3 of 186.0 ms) |
| GPU idle per frame | ~7.9 ms | ~8.6 ms |
| shape of the GPU work | one burst of ~8.2 ms with 2.0 ms idle inside it | two bursts: ~3.5 ms (2.7 busy), idle 2–3 ms, ~7.5 ms (6.2 busy) |

**Neither backend is GPU-bound.** The GPU is idle about half the time in both, and frames are paced by the CPU. For M4DX,
the 2.0 ms of idle inside each burst sits almost entirely in the frame prologue. Command buffers carrying ~2.5 µs of GPU work each arrive
about every 100–140 µs, CPU-paced, for ~3.5 ms (see §2). With normalisation, M4DX's GPU work per frame (6.25 ms) is about
the same as D3DMetal's (9.46 / 1.65 ≈ 5.7 ms). Without normalisation, M4DX is 34 % lower.

The M4DX log's `M4DX_STATS` lines near the trace (t = 222–226 s) give 116–118 presents/s and 3.4–3.7 GPU ms/frame. The
busy share agrees (40 % vs 45 %), but the present rate doesn't match the traced 71 fps. That stats window probably
precedes the Metal window, or tracing slowed the game. Don't mix the two sources.

## 2. Command buffers and encoders per frame

| per frame (median of clean frames) | M4DX (8 frames) | D3DMetal (5 frames) |
|---|---|---|
| commits (`metal-command-buffer-frame-assignment`) | 16 | 43 (≈ 29 without encoders) |
| command buffers with GPU work | **46** | 15 |
| encoders | **242** | 192 |
| render encoders | 163 | 150 |
| compute-channel encoders | **79**, of which **46 are ~2.3–2.8 µs** | 42 (24 compute + 18 blit), 2 tiny |
| Vertex / Fragment / Compute channel time | 1.94 / 3.07 / 1.54 ms | 3.33 / 5.84 / 2.02 ms |
| channel-time sum | 6.55 ms | 11.18 ms |
| GPU wall (busy) | 6.25 ms | 9.46 ms |
| **GPU time hidden by overlap** (sum − wall) | **0.30 ms (5 %)** | **1.72 ms (15 %)**, ≈ 1.04 ms normalised |

The big differences:
- **M4DX runs about 3× as many command buffers**, and almost every one has one ~2.5 µs compute-channel encoder at a
  boundary. Each commit also adds one unattributed ~2.5 µs compute kick (cmdbuffer 0x0), which is probably the queue
  `signalEvent`. That is ~0.1–0.2 ms of GPU time per frame. These buffers come in one at a time, CPU-paced, so the
  GPU spends ~1.8 ms of the frame prologue waiting between them.
- **M4DX hides almost no GPU time by overlap.** D3DMetal hides 15 % of its channel time (§4).
- Instruments' app-side encoder list (`metal-application-encoders-list`) is empty for M4DX's Metal 4 command buffers. M4DX
  counts above come from GPU intervals (encoder IDs).

## 3. Pass matching

Encoders of one M4DX frame and one D3DMetal frame were aligned by dynamic programming on order, kind (render vs compute
channel) and per-channel V/F/C time. Five frame pairs were used: 160–173 matched encoders per pair, and the match is stable
across pairs. Phases were cut on anchors that both backends share: the first render with > 100 µs vertex, the last
render with both V and F ≥ 100 µs before the first full-screen pass with > 120 µs fragment, the largest compute after it,
and the next V+F geometry pass. The phase names describe what the phases look like (V/F mix, position). They are guesses,
not confirmed attachments.

| phase (median ms/frame) | M4DX enc / channel-time / wall | D3DMetal enc / channel-time / wall | raw D/M | **wall lost, normalised** (M − D/1.65) |
|---|---|---|---|---|
| A pre-geometry: compute, copies, small passes | 46 (42 compute-ch, 36 < 10 µs) / 0.511 / 0.478 | 15 / 0.702 / 0.674 | 1.38 | **+0.07** |
| B main geometry, V+F heavy (G-buffer-like) | 8 / 1.350 / 1.350 | 8 / 2.093 / 2.062 | 1.55 | **+0.10** |
| C small passes + vertex-heavy passes (shadow-like) | 67 (24 compute-ch) / 1.666 / 1.640 | 46 / 3.185 / 2.399 | 1.91 | **+0.19** |
| D full-screen pass + big compute (lighting-like) | 11 / 0.594 / 0.594 | 12 / 0.957 / 0.885 | 1.61 | +0.06 |
| E full-screen passes after lighting | 34 / 0.778 / 0.760 | 33 / 1.653 / 1.294 | 2.12 | −0.02 |
| F late V+F geometry pass (forward-like) | 1 / 0.216 / 0.216 | 1 / 0.423 / 0.423 | 1.96 | −0.04 |
| G post / tail | 75 / 1.161 / 1.108 | 75 / 2.345 / 1.847 | 2.02 | −0.01 |
| total | 242 / 6.28 / 6.15 | 190 / 11.36 / 9.58 | 1.81 | +0.34 |

By channel over all matched passes, D/M is V 1.79, F 1.88 and **C 1.51**. M4DX's compute-channel work is relatively the
weakest, and its vertex work comes next.

The passes where M4DX loses most, ranked by normalised loss per frame (consistent across the 5 frame pairs):

1. **Largest geometry pass** (M4DX ~V 204 / F 220 µs; D3DMetal V 231–282 / F 310–393 µs): 17–99 µs, median ~55 µs.
   Raw D/M 1.27–1.58. Vertex is the relatively slow part. Nearby, M4DX runs two V+F passes (V 143/F 113 and V 103/F 101 µs)
   where D3DMetal has one encoder (V 259/F 260 µs) in at least one pair. This looks like a split or merge difference
   in the G-buffer-like phase.
2. **Large compute dispatch encoder, lighting-like** (M4DX ~217–233 µs; D3DMetal 252–341 µs): 24–65 µs.
3. **Early compute** (~97 µs vs 98–141 µs) and the next compute encoders of phase A (~45–83 µs each): 8–37 µs each.
4. **Small vertex-heavy render passes that are slower even in raw time**, in all 5 pairs. Example: M4DX V 24.5 / F 25.8
   µs vs D3DMetal V 17–22 / F 26–28 µs. Two or three more passes of M4DX V 21–23 / F 16–33 µs vs D3DMetal V 12–15 / F 10–14 µs.
   That is ~20–35 µs each per frame, and it holds even though D3DMetal ran at the lower perf state.
5. **Second geometry pass** (M4DX V 141–153 / F 63–88 µs; D3DMetal V 186–233 / F 98–125 µs): 7–32 µs.

These five add up to roughly 0.2–0.3 ms per frame, normalised. The overlap difference (§4) is larger than all of them
together.

## 4. Overlap

| per frame (median) | M4DX | D3DMetal (raw) |
|---|---|---|
| time with ≥ 2 encoders executing | 0.19 ms | **1.84 ms** |
| Vertex and Fragment channels busy at once | 0.06 ms | **1.10 ms** |
| Compute alongside Vertex or Fragment | 0.09 ms | 0.36 ms |
| Fragment work nested on the Fragment channel (depth ≥ 1, i.e. two fragment workloads at once) | ~0.07 ms | ~1.0 ms |
| GPU time hidden by overlap, by phase: C / E / G | 0.02 / 0.02 / 0.05 ms | **0.92 / 0.36 / 0.49 ms** (≈ 0.56 / 0.22 / 0.30 normalised) |

**D3DMetal overlaps a lot more**, in two ways:
- **Vertex of the next pass during fragment of the previous one** (1.1 ms/frame raw). Most of it is in the vertex-heavy,
  shadow-like phase C: 28 % of that phase's channel time is hidden.
- **Many independent small passes in flight at once.** For example, ~20 small full-screen passes (~20 µs of work each)
  have encoder spans of 340–580 µs. They run alongside the 335 µs lighting-like compute and each other. M4DX runs the
  same passes one after another (span = work).

M4DX's channel time is mostly serial: only 5 % is hidden. Matching D3DMetal's overlap would cut **~0.75–1.0 ms/frame** of GPU wall time
(0.74 from the frame-level totals, 0.99 from the phase sums C+E+G) at M4DX clocks (12–16 % of 6.25 ms). That only shows in frame time when the GPU is the
bottleneck. It isn't the bottleneck in this scene.

## Ranked gaps and what M4DX could change

All figures are ms/frame at M4DX clocks, with D3DMetal normalised by 1.65.

1. **No cross-encoder overlap: ~0.75–1.0 ms** (phase C 0.54, G 0.25, E 0.20; 0.74 from frame totals).
   - Evidence: the §4 numbers, plus D3DMetal encoder spans of 6–25× their own work.
   - What blocks it in M4DX, from `queue.rs` `Sync`:
     - UAV and aliasing barriers become All→All (`resource == 0`, about 77 UAV-only queue barriers per frame; see
       research/barrier_sources.md).
     - The producer barrier at the end of an encoder that waited (`end()`: after = every stage the encoder ran,
       before = `producer`, which includes Vertex whenever the D3D12 'after' state did) passes that full wait on to all
       later work.
     - The list-start (Fragment→Fragment) barrier.

     Together these make the next pass's vertex stage wait for the previous pass's fragment stage.
   - Hypotheses:
     - (a) Order UAV barriers by shader stage instead of All→All. That is draft PR #184, "UAV barriers order shader
       stages only", which this data supports.
     - (b) Keep consumer and producer `before` masks at Fragment when the D3D12 'after' state is
       PIXEL_SHADER_RESOURCE, RENDER_TARGET or DEPTH, and add Vertex only for NON_PIXEL_SHADER_RESOURCE, VB/IB/CB and
       INDIRECT_ARGUMENT, so vertex(N+1) can run during fragment(N).
     - (c) Don't let a producer barrier carry a later encoder's wait forward with all stages.

     This overlaps the barrier work in flight (#184, the stats-barrier-kinds census, #192). I'm reporting it, not
     implementing it.
2. **Phase C (vertex-heavy, shadow-like) wall: +0.19 ms.** All of it is overlap (point 1). M4DX's channel time in this
   phase is already lower than normalised D3DMetal. There are 24 compute-channel encoders here against D3DMetal's 10, so
   folding M4DX's own small compute/copy encoders into fewer encoders would also help.
3. **Main geometry phase B: +0.10 ms.** Its largest pass loses ~55 µs, mostly in the vertex stage, and one more V+F
   pass is split where D3DMetal has one encoder.
   - Hypothesis: vertex-fetch cost (MSC's stage-in, or pulling with format conversion) and the pass split. Each split
     re-loads and re-stores the G-buffer attachments.
   - Check: an Xcode GPU capture of M4DX's pass (our own Metal calls), with vertex-stage shader time per pipeline.
     Compare encoder boundaries with `M4DX_PASSLOG`, and with D3DMetal's attachment shapes from a GPU capture at the
     Metal API level only.
4. **Command-buffer / compute-channel fragmentation in the prologue (phase A): +0.07 ms GPU, plus ~1.8 ms of idle GPU
   time while it waits for the CPU.** M4DX has 46 command buffers per frame with one ~2.5 µs compute encoder each, plus a
   ~2.5 µs unattributed kick per commit. D3DMetal has 15 command buffers.
   - Hypothesis: these are M4DX's own boundary encoders (the ECL barrier command buffer in `ecl_barrier` when the queue is
     busy, list-start or producer-barrier encoders) plus the per-commit `signalEvent`.
   - What to change: batch HZD's many small ExecuteCommandLists into fewer commits, or move the barrier into the first
     real encoder of the next list (`barrierAfterQueueStages` on it) instead of an empty compute encoder.
   - Verify which encoders these are with `M4DX_PASSLOG` (the `X` lines) before changing anything. Most of the gain
     would come from the CPU side, which is the bottleneck here (see #194, research-live-cpu).
5. **Small vertex-heavy passes slower even raw: ~0.05–0.1 ms.** Three or four passes per frame take 20–35 µs longer in
   M4DX at a higher GPU clock. Both V and F are longer, so per-pass fixed cost is the suspect: Load/Store on attachments
   that D3DMetal clears or discards, or depth stored when it isn't needed.
   - Hypothesis: load/store inference. Draft PR #193 (DontCare after DiscardResource) and the cleared-attachment load
     action from #188 are the relevant levers. Confirm these passes' attachments with an M4DX GPU capture.
   - Compute is relatively weaker too (C 1.51 vs F 1.88): the lighting-like compute loses 24–65 µs. Look at the
     threadgroup size MSC picks, and at the argument-table/descriptor indirection for that kernel.

**Bottom line:** in this scene and these traces, M4DX's GPU work per frame is about the same as D3DMetal's once the perf-state
difference is allowed for, and lower in raw time (6.25 vs 9.46 ms). The largest structural gap is D3DMetal's
vertex/fragment and independent-pass overlap. M4DX loses that by serialising with barriers (~0.75–1.0 ms/frame). Neither
backend is GPU-bound here, so frame rate is decided on the CPU side.

## Reproducing

```
xcrun xctrace export --input <run>/Game_Performance.trace --toc
xcrun xctrace export --input <run>/Game_Performance.trace \
  --xpath '/trace-toc/run[@number="1"]/data/table[@schema="metal-gpu-intervals"]'
```
Tables used: metal-gpu-intervals, metal-gpu-state-intervals, metal-command-buffer-frame-assignment,
metal-application-command-buffer-submissions, ca-client-present-request, displayed-surfaces-interval,
gpu-performance-state-intervals, metal-io-surface-access, metal-current-allocated-size (M4DX 6.07 GiB, D3DMetal 6.44 GiB).
The Python parsers were kept with the traces on the Mac session (scratchpad `live/analysis-gpu/scripts/`) and are not in
git: `xparse.py` (xctrace XML with id/ref), `encframes.py` (encoders per GPU frame), `idle.py`, `align.py` (DP pass
alignment), `phases.py`, `phaseoverlap.py`, `pairrank.py`.
