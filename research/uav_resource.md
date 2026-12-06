<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Per-resource UAV barriers (M4DX_UAV_RESOURCE, 2026-12-06)

Ranked first in research/overlap2.md: 20 of HZD's 26 direct-queue compute encoders per frame still wait for
vertex/fragment work, and that was blamed on UAV barriers after G-buffer draws whose vertex shaders access
UAVs. D3D12 UAV barriers name a resource, M4DX dropped it. This branch keeps it and uses it. It stacks on
#216 (overlap2, with #214's M4DX_UAV_TRACK) and #217 (end-of-list barrier fix); merging those two needed one
rule: with a SyncTail (#216's flags) the next list adopts the pending barrier, so #217's tail barrier is
issued only when there is no SyncTail.

All numbers: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**, capture hzd3 (wire v27,
`m4dx-replay --uav-barriers`), base = `M4DX_ENCODE_ASYNC=queue M4DX_UAV_TRACK=1 M4DX_LIST_CARRY=1
M4DX_COPY_NARROW=2 M4DX_PRODUCER_NARROW=1` (#216's best set).

## Design

- **Wire v31** (30 is #211's): a UAV barrier sends its resource in `m4dx_cmd_barrier.texture` with both states
  UNORDERED_ACCESS (D3D12 transitions always change state, so it can't be one). NULL stays 0. The unix side
  turns it back into texture 0 for everything else (`uav_barrier_resource`), so with the flag off the stream
  is interpreted exactly as before. Older captures have 0 everywhere: global barriers, as before.
- **Registry** (`src/unix/src/uavres.rs`, filled only with the flag on): buffer GPU ranges -> handle
  (aliasing placed buffers go to a side list and make a lookup ambiguous = any), texture / view / buffer-view
  resource IDs -> the owning handle. Entries go when the handle is released.
- **Bindings per pipeline** (`RootSig::uav_use`): for each stage group (vertex-side, pixel, compute) the DXIL
  UAV bindings (PSV0) are mapped through the pipeline's root signature to root UAV slots or (table, index)
  slots, with #209's per-stage write scan. Heap indexing (SM 6.6), DXBC, unbounded or > 64-register
  ranges, stream output, a bound root signature with another hash, ExecuteIndirect with root-argument
  patches: "any UAV".
- **At each draw / dispatch** the slots are read from the bound root arguments and, for tables, from the
  shader-visible heap's CPU copy (MSC descriptor: GPU address, view ID), and noted per stage group
  (`Sync::uav_log`: stages, write, resource or any). `uav_access` stays the union of the log's stages.
- **A UAV barrier on R** (`Sync::uav_barrier_on`): dispatches after it wait for the stages that may have
  written R (or any UAV); render work also for the stages that only read R (a later render write isn't
  checked). The reads are kept in `uav_war` (R, stages): a later dispatch that may write R waits for them
  (`uav_before_dispatch`); at a list end they become a wait for dispatches (or go on in the SyncTail with
  M4DX_LIST_CARRY). Entries for R leave the log; "any" entries stay until a NULL UAV barrier or a full
  barrier. A NULL barrier stays global (and also waits for `uav_war`).
- **Transitions UAV -> shader-read** of R wait only for the stages that may have written R (was: every
  stage that touched any UAV).
- Needs M4DX_UAV_TRACK=1 (on its own the flag does nothing). With the flag off the code paths, the passlog
  and the barriers are those of the base.

## Census and estimate (hzd3 has no pResource, so this is an upper bound)

The binding resolution works on HZD: per frame (frames 20-39) the UAV accesses noted are 140 dispatches
with known resources (1 any), 75 vertex-side reads + 75 writes with known resources, 38 vertex-side and 38
pixel writes as "any".

`tools/replay/uav_estimate.py` re-simulates the compute slot of the pending barrier from a passlog of a run
with the flag on. For each global UAV barrier it takes H = the resources with a true hazard between the
accesses it covered and those until the next UAV/full barrier, and lets dispatches wait only for the stages
that wrote H: what HZD's barriers would give if each named exactly the right resources.

| per frame (frames 20-39) | now | ideal per-resource UAV barriers | + transitions only for work touching the resource |
|---|---|---|---|
| UAV barriers whose wait includes V/F | 66 | **1** | |
| compute encoders whose first wait includes V/F (of 26) | 18 (census tool: 20) | **18** | 16 |
| render encoders whose first wait includes Dispatch (of 143) | 71 | 64 | (27, optimistic: draws' SRVs not logged) |

**Per-resource UAV barriers remove almost every UAV-barrier wait on render work, but no compute encoder
stops waiting for render work**: every compute encoder that had a V/F wait from a UAV barrier also has one
from a transition. What puts V/F into the compute encoders' first waits (encoders per frame, after ideal
per-resource UAV barriers and transitions): RENDER_TARGET -> UNORDERED_ACCESS of a texture the encoder's
dispatches then access (132 contributions, many per encoder), RENDER_TARGET -> SRV of a texture they read
(16), COMMON/VERTEX_AND_CONSTANT_BUFFER -> UAV (16). Those are true data dependencies: the compute work
reads or writes what the render passes just produced.

So the remaining gap to D3DMetal's in-queue compute/render overlap is not barrier *precision* per resource.
A Metal queue barrier `after Fragment` waits for every earlier fragment stage of the queue, not only the pass
that produced the texture. The next lever is encoder-granular dependencies: wait for the producing encoder
only (MTL4 events/fences per encoder, or splitting the command buffer so independent render passes aren't
behind the barrier), so a dispatch can start while later or unrelated render passes still run, and render
passes that don't consume a dispatch's output don't wait for it (71 render encoders/frame wait for Dispatch
now).

## GPU time (hzd3, ABBA, 8 rounds each, `--no-images`, median of per-run medians over frames 5-59)

hzd3's UAV barriers name no resource, so this measures the flag's overhead and the narrower UAV->SRV
transitions only:

| | base (#216 + #217 merge c069026) | M4DX_UAV_RESOURCE=1 | change |
|---|---|---|---|
| GPU busy ms | 5.123 [5.110-5.170] | 5.128 [5.112-5.136] | +0.1 % (noise) |
| span ms | 8.453 [8.340-8.489] | 8.505 [8.418-8.563] | +0.6 % |
| CPU ms | 8.609 [8.516-8.635] | 8.656 [8.610-8.674] | +0.5 % (ranges overlap) |

Images: worst frame 0.0021 % of pixels changed vs base; base vs base 0.0021 %.

## Recording a capture with pResource (M2 Pro or Mac mini; needs the game)

```sh
cd <worktree of this branch>; tools/build.sh && tools/install-bottle.sh <HZD bottle used for captures>
tools/hzd.sh launch M4DX_CAPTURE=/path/hzd5 M4DX_CAPTURE_TRIGGER=/path/go M4DX_CAPTURE_FRAMES=60
#   in the usual benchmark scene: touch /path/go; wait for "m4dx: capture done" (meta.json: wire_version 31)
REPLAY=src/unix/target/x86_64-apple-darwin/release/m4dx-replay
export M4DX_ENCODE_ASYNC=queue M4DX_UAV_TRACK=1 M4DX_LIST_CARRY=1 M4DX_COPY_NARROW=2 M4DX_PRODUCER_NARROW=1
# A/B (ABBA, 8 rounds each, no --uav-barriers needed for v31):
$REPLAY /path/hzd5 out-base-N --no-images;  M4DX_UAV_RESOURCE=1 $REPLAY /path/hzd5 out-res-N --no-images
# census: how many UAV barriers name a resource, and what compute encoders still wait for
M4DX_UAV_RESOURCE=1 M4DX_PASSLOG=pl.log $REPLAY /path/hzd5 out-pl --no-images
grep -c '^u .* r ' pl.log; tools/replay/barrier_census.py pl.log 20-39; tools/replay/uav_estimate.py pl.log
# live popcheck: the same env on top of the popcheck's usual settings, plus M4DX_UAV_RESOURCE=1
```

## Tests

`tests/sync/uavres.cpp` (`uavrestest.exe`, in tools/run-tests.sh): eight scenarios with a slow shader on one
side of a UAV barrier: root UAVs with a barrier on an unrelated resource in between, a bounded descriptor
table, an unbounded table (any), NULL barriers, aliasing placed buffers addressed in their middle, render after
compute, compute write after a vertex-shader read (same list and next list of the call: the `uav_war` path),
compute after a pixel-shader write. A passlog of a run shows the per-resource path taken (208 per-resource
barriers, 8 of them empty, 24 deferred read waits).
