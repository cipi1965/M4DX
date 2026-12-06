<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Dispatch -> dispatch overlap inside compute encoders (2026-12-06)

Question: on the live M2 Pro, M4DX's compute channel time is 6.68 ms/frame vs D3DMetal's 6.34, and "hidden by
overlap" 1.69 vs 4.08 ms. research/async_compute.md, overlap2.md and enc_fence.md studied render -> compute
overlap. This looks at the other axis: consecutive dispatches inside one compute encoder, and adjacent compute
encoders.

All numbers: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**. Replay base: main 9bf7b2f defaults
(`M4DX_ENCODE_ASYNC=queue`) + `M4DX_UAV_TRACK=1 M4DX_LIST_CARRY=1 M4DX_PRODUCER_NARROW=1`,
`m4dx-replay <hzd3|hzd4> out --uav-barriers` (both captures record UAV barriers as texture 0 with no states;
`--uav-barriers` turns them into UAV barriers as the PE side sends them now).

## 1. How M4DX encodes dispatches

- MTL4 compute encoders have **no dispatch type** (`MTL4ComputeCommandEncoder.h`, SDK 27.2): unlike
  `MTLDispatchTypeSerial` in the old API, dispatches of one MTL4 encoder may run concurrently unless a barrier
  orders them. M4DX already puts consecutive dispatches of a list into one encoder (`Interp.cenc`), with nothing
  between them unless a barrier is pending.
- A D3D12 barrier recorded between two dispatches of the open encoder becomes (Sync::app_continue) an encoder
  barrier `barrierAfterEncoderStages:Dispatch|Blit beforeEncoderStages:Dispatch` plus the queue barrier Sync::emit
  takes. The encoder barrier waits for **every** earlier dispatch of the encoder; the queue barrier doesn't order
  the encoder's own dispatches at all (bench below).
- D3D12 semantics: dispatches with no barrier between them may run concurrently and in any order; a UAV barrier
  orders the UAV accesses before it against those after it, a transition orders the accesses of its resource. A
  barrier between two dispatches that share no resource orders nothing observable, so it can be skipped as long
  as every later dispatch that does touch a resource an earlier one wrote (or writes one an earlier one read) still
  waits.

## 2. Census (tools/replay/dispatch_census.py, frames 20-39, medians per frame)

The passlog now has `D <cs hash> <threadgroups>` per dispatch and `e <after>` per encoder barrier between
dispatches. The conflict columns come from a census build of #219 (uav-per-resource, edd2566) with the same two
lines, run with `M4DX_UAV_RESOURCE=1`: its `a`/`s` lines give each dispatch's resolved UAVs (written or not, from
#209's write scan) and SRVs.

| per frame | hzd3 | hzd4 |
|---|---|---|
| app compute encoders with dispatches | 26 | 26 |
| dispatches | 141 | 133 |
| consecutive dispatch pairs in one encoder | 115 | 107 |
| ... with an encoder barrier between them | **59** | **59** |
| ... from a NULL UAV barrier (all of them; 'after' includes Dispatch) | 59 | 59 |
| ... ordering dispatches that share no written resource (#219 resolution, hzd3) | **22.5** | |
| ... ordering conflicting dispatches | 36.5 | |
| ... unknown bindings ("any") | 0 | |
| compute encoder -> compute encoder splits (no render in between) | 8 | 8 |
| ... at a list end / at a query (timestamp) | 4 / 4 | 4 / 4 |

Dispatches per compute encoder: 1 (140 in 20 frames), 2 (140), 3 (120), then 4, 5, 11, 22, 23 and 33+ (20
each: the async-compute lists, 34 and 20 dispatches with no barrier at all). Threadgroups per dispatch: median
128, deciles 1 8 40 87 128 128 128 256 739: small dispatches that leave most of a 40-core GPU idle, where
serialising costs most.

HZD's direct-queue compute lists follow the pattern `D, UAV barrier, D, UAV barrier, ...`; ~40 % of those barriers
separate dispatches that touch different buffers. Encoder splits are few (8 per frame) and belong to other
work (list boundaries: boundary-idle agent; timestamp queries: ts-cpu agent), so they are not changed here.

## 3. Microbenchmark (bench/dispatchbench.m, bench/results/m5max-2026-12-06-dispatchbench.txt)

32 independent dispatches (64-thread groups, dependent ALU loop), one command buffer, median GPU time of 25
commits. Cost per dispatch vs "one encoder, no barriers":

| threadgroups x iters | encoder barrier | enc + queue barrier | queue barrier only | barrier every 4th | one encoder per dispatch | ... with consumer/producer barrier |
|---|---|---|---|---|---|---|
| 1 x 10 (fixed cost) | +1.0 us | +0.9 | 0.0 | +0.1 | +4.6 | +4.4 / +4.5 |
| 8 x 2000 | +26.6 | +26.6 | 0.0 | +5.9 | +9.7 | +27.6 |
| 64 x 2000 | +20.8 | +20.8 | 0.0 | +1.9 | +8.6 | +22.0 |
| 256 x 2000 | +7.6 | +7.2 | 0.0 | +4.4 | +2.3 | +11.5 |
| 1024 x 500 | +5.0 | +5.0 | 0.0 | +1.0 | +0.4 | +6.2 |
| 4096 x 200 | +2.2 | +2.2 | 0.0 | +0.5 | 0.0 | +3.4 |

- An encoder barrier fully serialises the chain: the cost is the lost overlap (up to the whole dispatch for
  small ones) plus ~1 us. `MTL4VisibilityOptionNone` doesn't change it.
- A queue barrier inside the encoder costs nothing and orders nothing within it.
- Separate encoders without barriers overlap partly (+2-10 us per split for small dispatches); with a consumer or
  producer barrier they serialise like an encoder barrier, plus ~1 us.

## 4. M4DX_DISPATCH_OVERLAP=1 (off by default)

Queue.rs `DispatchDeps`: the encoder barrier for a D3D12 barrier between dispatches is issued lazily.
- Each dispatch's accesses come from #219's resolution (`uavres.rs`, copied from #219 with `enabled()` also true
  for this flag; RootSig::uav_use/srv_use, sig::class_bindings): the pipeline's UAV and SRV bindings looked up in
  the bound root arguments and the shader-visible heap; UAVs count as written if the shader writes any UAV.
  Heap indexing, DXBC, unbounded or large ranges, another root signature, ExecuteIndirect: unknown ("any").
- When a dispatch would take an encoder barrier and only D3D12 UAV barriers and transitions between UAV/SRV states
  were recorded since the previous dispatch (no M4DX-own waits, copies, aliasing/COMMON or other states), the
  dispatches since the last encoder barrier become "pre"; the barrier is issued before the first later dispatch of
  the encoder that may write what they accessed, access what they wrote, access a resource those barriers
  transitioned, or whose accesses are unknown.
- The queue barrier (Sync::emit) and the encoder's producer barrier are unchanged, so other encoders are ordered
  as before. Copies in the encoder issue the Dispatch-inclusive barrier if a deferral is open, and reset the state
  to "unknown"; so do M4DX's own passes.
- With the flag off the code paths and the encoder stream are those of main (the only additions are passlog
  lines `D`, `e` and, with the flag, `o <barrier issued> <deferral open>`).

Effect on hzd3 (passlog, frames 20-39): encoder barriers between dispatches **59 -> 43 per frame** (16 skipped:
`o 0 1`; the census estimated 22.5 independent, the rest are ordered conservatively because a deferral stays open
until a conflicting dispatch).

Same on hzd4: 59 -> 43 per frame (`o 0 1`: 16 per frame).

### Metal System Trace (hzd3, deferred, `metal_trace.py summary`/`concurrency`, 59-frame dense window)

Perf states were similar in both runs (Maximum 38 % / 40 %); compare ratios.

| per frame (ms) | off | M4DX_DISPATCH_OVERLAP=1 |
|---|---|---|
| GPU busy | 5.788 | 5.577 |
| **compute channel** | **1.457** | **1.321 (-9.3 %)** |
| ... in command buffers with render work / compute-only | 0.914 / 0.543 | 0.868 / 0.453 |
| vertex / fragment channel | 2.031 / 3.012 | 2.010 / 2.945 |
| hidden by overlap (% of channel sum) | 0.712 (10.96 %) | 0.699 (11.13 %) |
| compute alongside V/F | 0.143 | 0.142 |
| encoders | 241.1 | 242.2 |

The compute channel time drops by ~0.14 ms per frame: the chains of small dispatches now overlap where they
are independent. Compute next to render work doesn't change (that is the render -> compute axis of
enc_fence.md).

### GPU time (ABBA, `--no-images`, median of per-run medians over frames 5-59; other agents' vkd3d runs and
replays were active during every run, the machine was heavily shared)

| run | off | on | change | rounds on faster |
|---|---|---|---|---|
| hzd3, 12 rounds (main 9bf7b2f + branch) | 5.032 [4.944-5.274] | 4.976 [4.880-5.503] | **-1.1 %** | 9 of 12 |
| hzd4, 8 rounds | 5.254 [5.059-5.468] | 5.286 [5.112-5.412] | +0.6 % | 3 of 8 |
| hzd3, 8 rounds (after merging main b54890b) | 5.652 [5.210-6.451] | 5.323 [5.125-6.368] | -5.8 % (noise) | 4 of 8 |

GPU busy on the M5 Max replay is within noise to -1 %. The replay is not GPU-bound per frame (frames run in
isolation, GPU at mixed perf states), and the M5 Max's 40 cores finish HZD's small dispatches quickly; the
compute-channel time is where the change shows. The live GPU-bound M2 Pro (where M4DX's compute channel is
6.68 vs D3DMetal's 6.34 ms/frame) is where it should be measured: the PR asks for an M2 Pro A/B and an HZD
popcheck. CPU: resolving each dispatch's bindings costs a few us per dispatch (span/CPU ms differ by
-9 % to +4 % between the A/Bs above, i.e. noise dominated).

Images: flag on vs off worst frame 0.0081 % of pixels changed (max channel difference 40); off vs off 0.0083 %
(40): the replay's own nondeterminism. After merging main b54890b: worst 0.0030 % on vs off.

## 5. Correctness

- `tests/sync/dispatch.cpp` (`dispatchordertest.exe`, in tools/run-tests.sh with and without the flag): 16
  iterations of RAW past an independent dispatch, WAR, WAW, a UAV -> SRV transition, a descriptor-table UAV, and
  independent dispatches with no barrier, all in one compute encoder with ~1-2 ms slow dispatches on one side.
  With `M4DX_BARRIERS=none` it fails 72 of 112 checks; with the flag it passes, and its passlog shows both
  paths (159 deferred barriers, 128 issued at the first conflicting dispatch).
- tools/run-tests.sh: all pass with the flag off and on (31/31 on 9bf7b2f, 35/35 after merging main b54890b).
- vkd3d-proton (Mac, `-j 6`, own bottle, flag on, merged build): 561/599, same as pm/m166-off.csv (561); the
  differences are the known flakes (device_factory, sdk_configuration*). Every UAV/bindless test passes.

## 6. What's left

1. **Lazier "pre" sets**: a deferral stays open until a conflicting dispatch; a conflict with any earlier
   dispatch issues an encoder barrier that waits for all of them. That is most of the gap between the 16
   barriers skipped per frame and the census's 22.5 independent pairs. Per-dispatch fences inside an encoder don't exist in Metal 4.
2. **Encoder splits between compute runs** (8 per frame: list ends and timestamp queries) cost +2-10 us each
   for small dispatches (bench). They belong to the boundary-idle and ts-cpu work and are left to them.
3. **Per-resource UAV barriers** (#219's wire v31 pResource): with a capture that names resources, the deferral
   could use the barrier's resource instead of the bindings; most HZD barriers here are NULL UAV barriers anyway.
4. `UavUse.writes` is per shader, not per binding: a dispatch that writes one UAV and reads another counts as
   writing both. A per-binding write scan would free more pairs.

## Reproducing

```
clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/dispatchbench.m -o dispatchbench && ./dispatchbench
export M4DX_UAV_TRACK=1 M4DX_LIST_CARRY=1 M4DX_PRODUCER_NARROW=1
M4DX_PASSLOG=pl.log m4dx-replay hzd3 out --no-images --uav-barriers                 # base
M4DX_DISPATCH_OVERLAP=1 M4DX_PASSLOG=pl-on.log m4dx-replay hzd3 out --no-images --uav-barriers
python3 tools/replay/dispatch_census.py pl.log 20-39
# conflict columns: the same with a build of #219 + the D/e passlog lines and M4DX_UAV_RESOURCE=1
dispatchordertest.exe Z:<repo>/tests/sync          (with and without M4DX_DISPATCH_OVERLAP=1)
```
