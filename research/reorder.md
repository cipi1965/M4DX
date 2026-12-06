<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Dependency-aware reordering within one ExecuteCommandLists call: M4DX_REORDER (2026-12-06)

Question: can reordering the encoders of one call (queue mode) give HZD the compute-next-to-render overlap that
D3DMetal gets (1.49 ms/frame same command buffer on the M2 Pro, M4DX ~0.2 ms)? research/enc_fence.md showed
that Apple GPUs finish render passes in order on the fragment side, so a dispatch that waits for a small pass
queued behind a big unrelated pass can't overlap the big pass, whatever it waits with. Reordering would move
the small producer (and its dispatches) ahead of the big pass.

**Answer for hzd3: no.** With the dependencies D3D12 lets us prove, no dispatch in the capture has a render
producer queued behind independent render work. That stays true without a size cap on producers, and even
when we assume that draws access no UAVs and read nothing through shader-visible states. The one legal move
per frame hoists a dispatch run that is already free to overlap (with ENC_FENCE it waits only for old
producers): GPU time is unchanged and planning costs 3–5 % CPU. What keeps HZD's compute away from render
work is dependency knowledge (UAV barriers with no resource, bindless reads), not encoding order.

All numbers: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**, capture hzd3 (wire v27),
`m4dx-replay --uav-barriers`. Base = enc-fence 516e829 (#216 + #217 + #220) with `M4DX_ENCODE_ASYNC=queue
M4DX_UAV_TRACK=1 M4DX_LIST_CARRY=1 M4DX_PRODUCER_NARROW=1 M4DX_ENC_FENCE=1`.

## 1. What was built (`M4DX_REORDER=1`, off by default; `=dry` plans and logs only)

src/unix/src/reorder.rs plans each call before the queue thread encodes it (Queue::run_deferred); queue.rs
encodes the result.

- **Items**: render units (consecutive draws of one list with the same render targets), compute units
  (consecutive dispatches), full-view clears, barriers, and stops (copies, ExecuteIndirect, resolves, UAV
  clears, aliasing barriers, rect clears, and whole lists that use queries, timestamps, predication or stream
  output).
- **Dependencies (D3D12, conservative)**: two units that share an attachment; a UAV barrier between two units
  that access UAVs, one of them writing (pipeline flags, #209/#214); a transition between two units that may
  access the resource in the states on either side, one of them a write state. Draws and dispatches "may
  access" any resource in any shader-visible state (bindless).
- **Planner**: from the last compute unit back, over a window of 96 items. G is the compute unit plus the units
  it depends on that can move: render units of up to `M4DX_REORDER_SMALL` draws (16) with plain pipelines,
  clears, and dispatches, but no dispatch ahead of a render unit of G (a render unit waiting for a dispatch of
  G would hold up every render encoder behind it). M is the units G jumps over, each independent of every G
  unit after it. A barrier that concerns only G travels with it. The scan stops at a barrier that concerns
  both, a split resource history, a unit that would lose a travelling barrier's ordering, a stop item, an
  independent dispatch, or a dependency that can't move. A move needs a render producer in G and at least
  `M4DX_REORDER_MIN_DRAWS` (32) draws of M ahead of it.
- **Rewrite**: the call becomes synthetic lists. A list that starts part-way through an original list first
  replays that list's state records (pipeline, root arguments, render targets, …).
- **Encoding**: markers around each move. `Begin` saves the SyncTail. G's lists are encoded `isolated`: their
  encoders take waits as consumer barriers only and issue no producer barriers, every barrier taken stays
  pending for later G encoders, and there is no carried pass. `End` restores the saved tail for M, so M is not
  ordered after G. `Merge`, where G used to be, adds what G left (`SyncTail::merge`: unions of the
  obligations, a three-way merge of `writers`/`states`, the earlier transition era).
- Flag off: no new code runs. A 60-frame passlog of this build with the flag off equals the base build's
  after handle normalisation: the direct queue line for line (175,970 lines), the other queues as a multiset
  (they interleave differently).

## 2. What the planner finds (frames 20–39, per frame)

26 direct-queue compute encoders are about 70 compute units (barriers split them). Reasons the backward scan
stopped (`Z try` lines, dry mode):

| stop reason | per frame | typical case |
|---|---|---|
| stop item | 22 | the call's first list (copies + timestamps), copies inside the post chain |
| window | 22 | the 22-dispatch chain (list 16): no render work within 96 items |
| transition that concerns both G and M | 8–14 | SRV→RT / RT→SRV / COMMON→UAV / VCB→UAV next to small post passes |
| depends on a big render pass | 9 | G-buffer compute after UAV-accessing G-buffer draws (85 draws); compute after the 117-draw shadow pass |
| dispatch feeding a render unit of G | 5–9 | the shadow-culling chain (R → C → R → C) |
| clear of a producer's attachment | 3 | |

**Moves**:

| planner setting | legal moves / frame | of them with a render producer (useful) |
|---|---|---|
| default | 1 (2 dispatches over 7 units, 223 shadow draws) | **0** |
| no size cap on producers (`M4DX_REORDER_SMALL=1000000`, clears move too) | 1 | **0** (2/frame jump < 32 draws) |
| what-if: draws access no UAVs (`M4DX_REORDER_ASSUME=uav`, dry only) | 1 | **0** |
| what-if: draws access no UAVs and read nothing through shader states (`=all`) | 1 | **0** (6/frame jump < 32 draws) |

The legal move is the shadow-culling dispatch run in list 6 of the main call. It waits only for fences of old
producers (the 256×256 pass before the shadow section) and never for the shadow passes. So it can already
overlap them: fencebench's R2,R1,C layout shows that a dispatch isn't held up by independent render work
queued before it.

The reverse direction: render work after a dispatch that doesn't depend on it, which could run alongside it
if moved ahead (`M4DX_REORDER_SINK=1`, dry, frame 25). With the real model, the most per compute unit is 9
draws (tiny passes); every other unit hits a consumer right away. With the `all` what-if it would be 807
draws (the shadow passes after the culling chain), 176 (G-buffer) and 77. The overlap HZD could have is gated
by dependency knowledge.

## 3. Measurements

Barrier census (`tools/replay/barrier_census.py`, frames 20–39): unchanged by the move. Compute encoders whose
first wait includes V/F: 11 → 11; fence waits 57 → 57–61; render encoders whose first wait includes Dispatch:
73 → 72–73.

GPU (ABBA rotation, 10 rounds, `--no-images`, median of per-run medians over frames 5–59, no vkd3d run active):

| config | GPU busy ms | vs base | span ms | CPU ms |
|---|---|---|---|---|
| base (516e829) | 5.122 [5.086–5.276] | | 8.708 | 8.873 |
| this build, flag off | 5.111 [5.085–5.303] | −0.2 % | 8.710 (0.0 %) | 8.871 (0.0 %) |
| `M4DX_REORDER=1` (planner, 0 moves) | 5.110 [5.090–5.167] | −0.2 % | 9.011 (+3.5 %) | 9.148 (+3.1 %) |
| `+ M4DX_REORDER_ANY=1` (the legal move, 1/frame) | 5.128 [5.101–5.332] | +0.1 % | 9.116 (+4.7 %) | 9.294 (+4.7 %) |

Two earlier 8-round A/Bs of a version that moved the same run (with and without its producer pass) gave
+0.5 % and +1.2 % GPU busy. vkd3d runs were active during the second.

Metal System Trace (deferred, `metal_trace.py concurrency`, 59-frame dense window, per frame; perf states
differ, so compare ratios): compute in command buffers with render work 0.905 / 0.978 ms. Compute alongside
V/F from the same command buffer was 0.200 ms (22.1 %) for base and 0.213 ms (21.8 %) with the move. Compute in
compute-only command buffers was 0.507 / 0.559 ms, with **0.000** alongside V/F.

Images (one image run each, `tools/replay/compare.py`): worst frame 0.0026–0.0044 % of pixels changed vs base.
That is within the replay's own nondeterminism (base vs base 0.0026–0.0044 %).

Not run: tests/sync (no reorder test), tools/run-tests.sh, the vkd3d suite. This is research, not a PR.

## 4. What would help instead

1. **Dependency knowledge.** Keep `pResource` of UAV barriers on the wire and track what each draw and
   dispatch binds: root descriptors, descriptor tables at submit time, vertex/index/indirect buffers (the
   per-resource direction of research/uav_resource.md). That turns "any draw may read any SRV" and "every
   G-buffer draw may touch every UAV" into real sets. The reverse-direction what-if (807 / 176 / 77 draws a
   dispatch could overlap) is the size of that prize. Once it exists, this branch's isolated encoding and tail
   merge are the machinery for "render ahead of an unrelated dispatch" moves.
2. **Compute-only command buffers** (0.5 ms/frame with no overlap): the async-compute queue's work and the
   small compute-only calls on the direct queue run alone, ordered by cross-queue waits and the per-call
   ExecuteCommandLists barrier. That is a scheduling question across calls and queues, not within a call.

## Reproducing

```
export M4DX_ENCODE_ASYNC=queue M4DX_UAV_TRACK=1 M4DX_LIST_CARRY=1 M4DX_PRODUCER_NARROW=1 M4DX_ENC_FENCE=1
M4DX_REORDER=dry M4DX_PASSLOG=pl.log m4dx-replay hzd3 out --no-images --uav-barriers   # Z try / Z move lines
M4DX_REORDER=dry M4DX_REORDER_ASSUME=all M4DX_REORDER_SINK=1 ...                         # what-ifs (dry only)
M4DX_REORDER=1 [M4DX_REORDER_ANY=1] ...                                                  # encode the moves
```
