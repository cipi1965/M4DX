<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Render work waits for dispatches only where it touches their data: M4DX_RENDER_DEPS (2026-12-06)

research/reorder.md found that what keeps HZD's render work behind its compute work is dependency knowledge on
the render side: 73 render encoders per frame wait for Dispatch, because a barrier whose 'before' state includes
compute work made the next render encoder wait for every earlier dispatch ("any draw may read any resource in a
shader-visible state"). This branch resolves what each draw and dispatch can access (extending #219's UAV
resolution to SRVs, CBVs, vertex/index buffers and indirect arguments) and lets render work wait only where it
touches what an unordered dispatch accessed. It stacks on #219 (M4DX_UAV_RESOURCE) and #220 (M4DX_ENC_FENCE).

All numbers: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**, capture hzd3 (wire v27), `m4dx-replay
--uav-barriers`. Base = main (queue mode by default) + #219 + #220 with `M4DX_UAV_TRACK=1 M4DX_LIST_CARRY=1
M4DX_PRODUCER_NARROW=1 M4DX_ENC_FENCE=1 M4DX_UAV_RESOURCE=1`; the flag-off build is that base (a 60-frame passlog of
this build with the flag off equals the one of the same tree without this change, as a multiset of lines).

## Design (`M4DX_RENDER_DEPS=1`, off by default; queue mode with a SyncTail, LIST_CARRY, PRODUCER_NARROW, UAV_RESOURCE)

- **Bindings** (`RootSig::read_use`, pipeline.rs): per stage group (vertex-side, pixel, compute) the DXIL SRV and CBV
  bindings (PSV0) map through the root signature to root descriptors or (table, index) slots, like #219's UAVs
  (CBVs in root constants: no resource). Heap indexing (SM 6.6), DXBC, unbounded or large ranges, another root
  signature: "any".
- **Dispatch log** (`Sync::rd_dispatch`): each dispatch (also ExecuteIndirect dispatches) notes the UAVs it may
  write or read and the resources it reads (SRVs, CBVs, indirect arguments). M4DX's own passes, copies, UAV
  clears and resolves are ordered within the list by their own All->All wait; when a list ends with that wait
  still pending for render work (it ends with the list), the log gets "any" (`rd_unknown`).
- **Obligations** (`Sync::rd_oblige`): a D3D12 barrier whose 'after' stages include Dispatch and whose 'before'
  stages include render stages no longer puts Dispatch into the render slot of the pending barrier. Instead:
  a transition of R leaves an obligation on R if a logged dispatch may have accessed R (none if none did; R
  if the log has "any"); a UAV barrier on every UAV leaves one per UAV the logged dispatches accessed ("any"
  if one was unknown); a named UAV barrier (#219, wire v31) one on its resource. Aliasing barriers and more
  than 256 obligations keep the old rule. The compute part of the barrier is unchanged, and the render part
  keeps its other stages (Vertex/Fragment waits, deferred geometry waits, Fragment->Vertex rules).
- **Draws and passes** (`rd_draw`, `pass`): while obligations exist, each draw resolves what it may read (SRVs,
  CBVs, read-only UAVs, vertex buffers, the index buffer, ExecuteIndirect arguments and count) and write
  (written UAVs, stream output = any, attachments), per stage group. A draw that reads a resource a dispatch
  wrote, or writes one a dispatch read or wrote, gets a queue barrier after Dispatch, before every render stage,
  in its encoder (also mid-pass; Metal honours Dispatch->Vertex there). Attachments are checked when a render
  encoder begins (clears included).
- **Retiring**: after such a wait the encoder ends with a producer barrier to later render stages (as the base
  does for any render encoder that takes a barrier), so every obligation and the log go. Also when a render
  encoder takes a pending barrier that waits for Dispatch with every render stage (an M4DX pass's All->All). The
  log and obligations travel to the next list in the SyncTail; the next call starts empty (its ECL barrier).
  Keeping obligations after a wait instead (so later render work that doesn't touch them stays free) was worse:
  101 of 143 render encoders per frame then waited for Dispatch, because each such wait also waits for later
  dispatches.
- Diagnostics in the passlog: `o` (obligations), `Dh` (the resources that made a draw wait), `q 8000000 .. d`
  (the waits), `D freed waited` (per render encoder the base rules would have made wait for Dispatch: draws
  encoded before any Dispatch wait in it). `tools/replay/barrier_census.py` counts them.

## Census (frames 20-39, per frame, median)

| | base | RENDER_DEPS |
|---|---|---|
| render encoders whose first wait includes Dispatch (of 143) | 71 | **2** |
| render encoders with any wait (queue barrier or deferred geometry wait) on Dispatch | 75 | **17** |
| queue barriers on render encoders waiting for Dispatch | 78 | 16 (15 of them RENDER_DEPS waits) |
| render encoders the base would have made wait for Dispatch | | 75, of which 14 still wait (for a resource) |
| **draws freed** (in those encoders, before any Dispatch wait) | | **274.5** (214-297) |
| barriers leaving obligations / with no dispatch-touched resource | | 212 / 217 |
| compute encoders whose first wait includes V/F | 11 | 11 |

The remaining waits are true dependencies: e.g. the G-buffer chunks, where a dispatch writes two buffers
(`UAV -> VERTEX_AND_CONSTANT_BUFFER`) that the next pass's vertex shaders read (`Dh 1b r:<both buffers>`), and
render targets a dispatch read before they are rendered to again.

## GPU time (ABBA, 10 rounds each, `--no-images`, median of per-run medians over frames 5-59, no vkd3d run active)

| A/B | config | GPU busy ms | vs base | span ms | CPU ms |
|---|---|---|---|---|---|
| 1 | base | 5.099 [5.073-5.114] | | 8.518 | 8.678 |
| | RENDER_DEPS | 5.024 [5.001-5.036] | **-1.5 %** | 8.632 (+1.3 %) | 8.798 (+1.4 %) |
| 2 | base | 5.096 [5.065-5.118] | | 8.530 | 8.687 |
| | RENDER_DEPS | 5.032 [5.006-5.053] | **-1.3 %** | 8.607 (+0.9 %) | 8.749 (+0.7 %) |

GPU ranges don't overlap. The CPU cost (+0.7-1.4 %, ~0.1 ms/frame) is the per-draw resolution while obligations
exist and the dispatch log; the replay is CPU-bound on this machine (span follows CPU), the M2 Pro target is
GPU-bound.

## Where the gain is (Metal System Trace, deferred, `metal_trace.py summary` / `concurrency`, 59-frame dense
window, two runs each, ABBA; perf states 48-53 % Maximum, so compare ratios)

| | base 1 / 2 | RENDER_DEPS 1 / 2 |
|---|---|---|
| compute alongside V/F, ms/frame | 0.208 / 0.196 | 0.196 / 0.198 |
| ... same command buffer | 0.202 / 0.190 | 0.156 / 0.161 |
| Vertex & Fragment at once, ms/frame | 0.408 / 0.400 | **0.481 / 0.503** |
| hidden by overlap, % of channel sum | 12.2 / 12.1 | **12.7 / 12.8** |

**The gain is render/render overlap, not compute next to render.** Compute alongside V/F stays at ~0.2 ms per frame
(D3DMetal on the M2 Pro: 1.49 ms same-CB). Why: of the 75 render encoders per frame freed from their Dispatch
wait, about 60 still begin with a queue barrier on every earlier vertex/fragment stage (`Q 1b`, from render->render
transitions such as RENDER_TARGET -> SRV), so they start when the earlier render work drains, which is also
when the dispatches between (waiting for part of that render work, #220) start; the dispatches are short
(~0.9 ms per frame over 26 encoders). The next lever is the render->render side: wait for the producing render
encoder (fences, as #220 does for compute consumers) instead of every earlier V/F stage.

## Images

One image run each, `tools/replay/compare.py`: worst frame 0.0022-0.0035 % of pixels changed vs base; base vs base
0.0035 %.

## Tests

`tests/sync/renderdeps.cpp` (`renderdepstest.exe`, in tools/run-tests.sh): ten scenarios, each one
ExecuteCommandLists call of 6 iterations, every step its own list, a dispatch that writes (or reads) only at the end
of a ~2M-iteration loop and a draw that reads (or writes) first thing: root SRV in the pixel shader (plus an
unrelated draw reading another buffer, which runs free), root SRV in the vertex shader, root CBV, vertex buffer,
index buffer, ExecuteIndirect arguments, texture through UAV/SRV descriptor tables, write after read (render target
the dispatch read), placed buffers aliasing the same memory (ambiguous address: "any"), and ten unrelated passes
(more than one chunk) between the barrier and the draw. A passlog of a run shows all 60 dependent draws waiting
and 66 unrelated draws freed. Passed 5/5 runs with the flag (with copysynctest, encfencetest, uavrestest);
tools/run-tests.sh 31/31 with the flag on and off. Not shown: a failure with a build that skips the waits (such
builds aren't run here without asking).

## Reproducing

```
export M4DX_UAV_TRACK=1 M4DX_LIST_CARRY=1 M4DX_PRODUCER_NARROW=1 M4DX_ENC_FENCE=1 M4DX_UAV_RESOURCE=1
M4DX_RENDER_DEPS=1 M4DX_PASSLOG=pl.log m4dx-replay hzd3 out --no-images --uav-barriers
python3 tools/replay/barrier_census.py pl.log 20-39      # D_*, o_*, Q_rdeps_wait, render_any_wait_on_compute
grep '^Dh' pl.log | head                                  # what made draws wait
```
