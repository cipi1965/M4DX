<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Compute next to render in one queue: what still orders them (2026-12-06)

Goal: D3DMetal runs much more compute alongside vertex/fragment work than M4DX, and does it inside the direct queue.
On s2's GPU-bound M2 Pro (HZD, `metal_trace.py concurrency`), compute alongside V/F per frame was D3DMetal **2.204 ms**
(1.493 from the same command buffer as the render work) vs M4DX **0.804 ms** (0.258 same command buffer). This branch
builds on #214 (M4DX_UAV_TRACK, research/async_compute.md) and on `M4DX_ENCODE_ASYNC=queue` (#208/#210, default in
#215), where the lists of one ExecuteCommandLists call are encoded in order on the queue thread.

All numbers: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**, capture hzd3 (wire v27), `m4dx-replay
--uav-barriers`, `M4DX_ENCODE_ASYNC=queue`, main 2b63e7c + #214.

## 1. Three flags (all off by default, queue mode only)

Since 2026-12-06 `M4DX_LIST_CARRY` and `M4DX_PRODUCER_NARROW` are **on by default** (with `M4DX_UAV_TRACK` and
`M4DX_QUEUE_THREADS=2`; NOTES.md, branch `best-default`); `=0` turns each off. `M4DX_COPY_NARROW` stays opt-in.

| flag | what |
|---|---|
| `M4DX_LIST_CARRY=1` | Each list starts from the barrier state the previous list of its call ended with (`SyncTail`): the D3D12 part of the pending barrier, the attachments written since the last fragment wait, deferred geometry waits and #214's UAV-accessed stages. Replaces the list-start rules (every shader stage touched, geometry waits on everything, Fragment→Fragment). The first list of a call starts empty: the call's barrier, or an idle queue, ordered everything earlier. |
| `M4DX_COPY_NARROW=1` | A blit copy whose source and destination are in copy states by the call's barriers waits only for those barriers (already pending) and for earlier copies (Blit→Blit), not for everything before it. A resource counts as in its copy state if it was transitioned into it in this call, or had no transition in this call and is an upload-heap source / readback-heap destination. Later work still waits for the copy itself (its Blit stage; an own wait that ends with the list), for applications that use a copy's result without the barrier D3D12 requires. ResolveQueryData copies, staged/converted copies, resolves and UAV clears keep the full rule. (A former `=2`, which trusted any resource with no transition in the call and dropped the wait after the copy, failed `bctest` and `gathertest` every time: those tests copy into a COPY_DEST texture and sample it with no barrier. It was removed.) |
| `M4DX_PRODUCER_NARROW=1` | The pending barrier is kept per encoder kind (compute, render). An encoder takes only its kind's part, and its producer barrier passes it on only to its own kind; the other kind's part stays pending for that kind's next encoder (and across lists: the tail). Before, an encoder that took a barrier made every later encoder of the other kind wait for it, and a wait left for one kind widened the 'after' stages of every later barrier of the other kind. M4DX's own waits (copies, internal passes) still go to both kinds. |

Any of them makes the lists of a call hand on a tail; the pending barrier then survives a list end. With every flag
off nothing changes: the passlog event counts of a flags-off run equal those of main + #214 (60 frames, every event
kind), and images match.

### A bug the tail fixes (main, both encode modes)

A D3D12 barrier recorded at the **end** of a list is dropped on main: the pending barrier dies with the list, and the
next list of the same call starts with only Fragment→Fragment. `tests/sync/copysync.cpp` (new, `copysynctest.exe`)
puts each step of four producer→copy→consumer chains in its own list of one call. Main fails its scenarios C (dispatch
reading a copy's destination after a clear) and D (draw reading a copied vertex buffer after an unrelated dispatch) in
about half the runs with `M4DX_ENCODE_ASYNC=queue`, and in every run with encode-at-Close (2–5 of 32 checks).
`M4DX_LIST_CARRY=1` passed 28 of 28 runs. It is not in `tools/run-tests.sh` because main fails it.

There is also a rarer failure that this branch does not explain: scenario C sometimes reads the previous
iteration's value with configurations whose encoding of C is identical to a passing one (a passlog diff of
`M4DX_LIST_CARRY=1` with and without `M4DX_UAV_TRACK=1` is empty, yet the second failed 5 of 14 runs while the first
passed 28 of 28, with other agents' GPU work running at different times). It still fails when the reading dispatch
waits for all stages, or when every compute encoder ends with a producer barrier to all stages; it passed
`M4DX_BARRIERS=always` (6/6) and `M4DX_LIST_SYNC=1` (6/6). Until it is understood, treat `copysynctest` failures in
scenario C/D at a low rate as not attributable to one flag, and treat `M4DX_PRODUCER_NARROW` and `M4DX_COPY_NARROW`
as unproven by it (both showed C/D failures in some batches).

## 2. Barrier census, per frame (frames 20–39, `tools/replay/barrier_census.py`)

base = main + #214 with `M4DX_UAV_TRACK=1`; every column below has `M4DX_UAV_TRACK=1` except main.

| | main | base | LIST_CARRY | COPY_NARROW=1 | PRODUCER_NARROW | all (=1) | all (former =2, removed) |
|---|---|---|---|---|---|---|---|
| full barriers (copies, own passes) `I`+`T` | 50 | 50 | 50 | 28 | 50 | 28 | 16 |
| copies taking the narrow rule | 0 | 0 | 0 | 22 | 0 | 22 | 34 |
| UAV waits on every shader stage at a list start | – | 33 | 1 | 33 | 33 | 1 | 1 |
| deferred geometry waits on everything | 20 | 20 | 2 | 20 | 20 | 2 | 3 |
| producer: render encoder → later dispatches | 144 | 144 | 155 | 155 | 1 | 1 | 1 |
| producer: compute encoder → later render work | 27 | 26 | 26 | 26 | 4 | 4 | 3 |
| queue barriers waiting for all stages | 13 | 13 | 62 | 64 | 13 | 12 | 11 |
| compute encoders whose first wait includes V/F (of 26) | 26 | 26 | 20 | 26 | 26 | 20 | 20 |
| render encoders whose first wait includes Dispatch (of 143) | 114 | 106 | 125 | 124 | 82 | 74 | 74 |

LIST_CARRY or COPY_NARROW alone carry a pending barrier into lists where a COMMON transition left a wait on all
stages for the other encoder kind; merged into one barrier, it widens later ones (62–64 all-stage waits). The
per-kind slots of PRODUCER_NARROW remove that, which is why the flags work best together.

The query resolves (14 per frame on the direct queue, each in a list of its own) keep full barriers: the query heap
is written by M4DX's own passes, which no D3D12 barrier orders.

## 3. GPU time (ABBA rotation, 8 rounds, `--no-images`, median of per-run medians over frames 5–59)

| config | GPU busy ms | vs base | span ms | CPU ms |
|---|---|---|---|---|
| base (run 1 / run 2) | 5.317 [5.293–5.336] / 5.316 [5.274–5.325] | | 8.651 / 8.622 | 8.790 / 8.775 |
| LIST_CARRY | 5.193 / 5.190 | **−2.3 / −2.4 %** | −1.7 / −1.3 % | −1.4 / −1.1 % |
| COPY_NARROW=1 | 5.356 | +0.7 % | +0.4 % | +0.4 % |
| PRODUCER_NARROW | 5.317 | 0.0 % | −0.1 % | +0.1 % |
| LIST_CARRY + COPY_NARROW=1 | 5.194 | −2.3 % | −1.7 % | −1.0 % |
| LIST_CARRY + PRODUCER_NARROW | 5.162 [5.136–5.172] | **−2.9 %** | −1.8 % | −1.7 % |
| all three (=1) | 5.149 / 5.161 | −3.2 / −2.9 % | −1.8 / −1.7 % | −1.7 / −1.6 % |
| all three (former COPY_NARROW=2, removed) | 5.139 [5.114–5.146] | **−3.3 %** | −2.3 % | −2.0 % |

Ranges of the winning configs don't overlap base's. Images: every config differs from main by no more than main
differs from itself (worst frame 0.0028–0.0044 % of pixels changed, max channel difference ≤ 35; main vs main
0.0026 %, ≤ 35): the replay is not bit-deterministic.

Full Mac vkd3d-proton suite (`tools/run-vkd3d.py -j 8`, own bottle, queue mode), vs pm/m166-off.csv (561 raw / 563
with flakes): queue alone 562; LIST_CARRY 563; COPY_NARROW=1 563; PRODUCER_NARROW 563; all three (=1, with
UAV_TRACK) 563; all three with the former COPY_NARROW=2 561 (lost only the known flake test_sdk_configuration1, timeout).
No test lost by any flag.

## 4. Where the overlap went (Metal System Trace, deferred, `metal_trace.py summary` / `concurrency`)

Per frame over frames 1–59 of the replay (window = the dense part, `--frames 59`). Instruments induced different
GPU performance states per run, so compare ratios, not milliseconds.

| | perf state (Max) | busy | channel sum | hidden by overlap | V&F at once | compute alongside V/F | same CB |
|---|---|---|---|---|---|---|---|
| main | 67 % | 5.082 | 5.640 | 0.558 (9.9 %) | 0.265 | 0.137 | 0.133 |
| base (2 runs) | 63 / 51 % | 5.265 / 5.602 | 5.850 / 6.228 | 10.0 / 10.1 % | 0.285 / 0.300 | 0.138 / 0.150 | 0.133 / 0.144 |
| LIST_CARRY | 67 % | 5.109 | 5.723 | 10.7 % | 0.358 | 0.127 | 0.122 |
| COPY_NARROW=1 | 70 % | 5.112 | 5.612 | 8.9 % | 0.264 | 0.110 | 0.105 |
| PRODUCER_NARROW | 69 % | 5.130 | 5.638 | 9.0 % | 0.264 | 0.116 | 0.112 |
| all (=1) | 44 % | 5.840 | 6.555 | 10.9 % | 0.421 | 0.137 | 0.131 |
| all (former =2) | 50 % | 5.524 | 6.262 | **11.8 %** | 0.408 | 0.183 | 0.177 |

**The gain is render/render overlap, not compute next to render.** LIST_CARRY lets the first passes of a list run
alongside the last ones of the previous list (V&F at once +25–45 %). Compute alongside V/F stays at 0.11–0.18 ms
(base varies 0.138–0.150 between two runs).

## 4b. Follow-up (after s2's M2 Pro A/B)

s2, M2 Pro, HZD live, vs A (queue mode + UAV_TRACK): **B2 = LIST_CARRY + PRODUCER_NARROW: +2.2 % GPU, +1.5 % fps,
popcheck clean.** B4 = B2 + COPY_NARROW=2: +0.1 %, no gain over A (M2 Pro numbers are s2's).

`COPY_NARROW=2` alone failed `bctest` and `gathertest` every time: both copy from an upload buffer into a texture
created in COPY_DEST and sample it with no barrier. `=2` counted the texture as in its copy state (no transition in
the call) and also dropped every wait after the copy, so the sampling dispatch raced it. `=2` is removed. `=1` now
keeps a wait after every narrowed copy on the copy's own Blit stage (an own wait, dropped at the list end like the
full rule's), so a result used without a barrier is still ordered; before the copy it still waits only for its
barriers and earlier copies.

After the change (M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3):
- `tools/run-tests.sh`, queue mode: 24/24 pass with no flag, each flag alone, and all together (with UAV_TRACK).
- Census: unchanged except the extra post-copy waits (22 narrowed copies per frame, 28 full barriers).
- ABBA, 8 rounds, `--no-images`: base 5.312 ms; LIST_CARRY + PRODUCER_NARROW **−3.1 %**; all three −3.0 %;
  COPY_NARROW=1 alone +1.1 %. COPY_NARROW adds nothing on top of B2, as on s2's M2 Pro.
- Images within main-vs-main noise (worst 0.0022 % / 0.0045 %).
- vkd3d: COPY_NARROW=1 561 (lost only the known flake device_factory_create_device, timeout); all three 563.

## 5. What still keeps compute away from render work

With all flags, 20 of HZD's 26 direct-queue compute encoders per frame still wait for render work, and 74 render
encoders for dispatches. Almost all of those waits are **UAV barriers (and UAV→SRV transitions) after draws whose
shaders access UAVs**: HZD's G-buffer vertex shaders declare UAVs (26 pipelines write UAVs from vertex-side stages,
22 only read them; passlog `A` lines), so #214's tracking counts the vertex and fragment stages as having accessed
UAVs, and the next UAV barrier makes the dispatch wait for them (`u 800001b` after the G-buffer lists). Producer
chains and list starts no longer add to it.

A stage-level barrier can't do better: a UAV barrier names no resource on the wire (`pResource` is dropped), and with
bindless UAVs the encoder doesn't know which resources a draw wrote. The next steps, ranked:

1. **Per-resource UAV barriers.** Keep `pResource` of UAV barriers on the wire, track which UAVs each draw/dispatch
   binds through root descriptors and descriptor tables (heap-indexed access stays "any"), and let a UAV barrier on R
   wait only for stages that may have accessed R. Where D3DMetal's in-queue overlap likely comes from; needs a wire
   change and descriptor tracking.
2. **Written vs read UAV stages** (#209's DXIL scan): a later *read-only* consumer needs to wait only for stages that
   wrote. Dispatches almost always write, so this mostly helps render consumers.
3. **The rare copysynctest failure** above: worth a minimal Metal reproducer (blit in a compute encoder, then a
   dispatch reading through a root SRV, across command lists), because it may also affect main.

## Reproducing

```
M4DX_ENCODE_ASYNC=queue M4DX_UAV_TRACK=1 M4DX_LIST_CARRY=1 M4DX_COPY_NARROW=1 M4DX_PRODUCER_NARROW=1 \
  M4DX_PASSLOG=pl.log m4dx-replay hzd3 out --no-images --uav-barriers
python3 tools/replay/barrier_census.py pl.log 20-39
xcrun xctrace record --template 'Metal System Trace' --no-prompt --output t.trace --env M4DX_ENCODE_ASYNC=queue \
  --env M4DX_LIST_CARRY=1 ... --launch -- m4dx-replay hzd3 out --no-images --uav-barriers
tools/trace/metal_trace.py concurrency t.trace --process replay --window <dense part> --frames 59
copysynctest.exe Z:<repo>/tests/sync     (in a test bottle, with the flags in the environment)
```
