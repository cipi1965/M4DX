<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Encoder-granular dependencies: M4DX_ENC_FENCE (2026-12-06)

research/overlap2.md (#216) and research/uav_resource.md (#219) found that 18–20 of HZD's 26 direct-queue compute
encoders per frame wait for vertex/fragment work because of true data dependencies, and that a Metal 4 queue
barrier (`barrierAfterQueueStages:Fragment beforeStages:Dispatch`) waits for every earlier fragment stage on the
queue, not just the pass that produced the data. This branch tries the next lever: an `MTLFence` from the producer
render encoder to the consumer compute encoder.

All numbers: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**. Branch base: c069026 (#216 overlap2 + #217
eol-barrier-fix merged, the base #219 used). Replay base flags: `M4DX_ENCODE_ASYNC=queue M4DX_UAV_TRACK=1
M4DX_LIST_CARRY=1 M4DX_PRODUCER_NARROW=1`, `m4dx-replay hzd3 ... --uav-barriers`.

## 1. Microbenchmark (bench/fencebench.m, bench/results/m5max-2026-12-06-fencebench.txt)

One MTL4 queue: R1 a big unrelated render pass, R2 a small pass writing texture T, C a dispatch reading T first
thing (checked on the CPU every rep). (a) a queue barrier Fragment→Dispatch on C vs (b) R2 `updateFence:
afterEncoderStages:Fragment`, C `waitForFence:beforeEncoderStages:Dispatch`.

- **Correct in every case**: 0 stale reads with fences in one command buffer, with C in a second command buffer of
  the same commit or of a separate commit, with one fence object reused by every group, and with a
  Dispatch→Dispatch queue barrier next to the wait. Without sync every group reads stale data.
- **Overlap depends on where the producer sits in the fragment pipeline.** Precise timestamps show at most two
  render passes in flight and in-order completion on the fragment side: R2 encoded right after R1 finishes when R1
  does (T0[14–1174] µs next to B0[0–1176]). So with one group R1,R2,C the fence gains nothing (3.3 % overlap vs
  2.9 %), while R2,R1,C gains everything (89.7 % vs −0.8 %). Four groups R1,R2,C: 74.6 % vs 33.2 % (C_g starts when
  R2_g ends, while the queue barrier also waited for R1_g, which runs alongside R2_g). Other layouts (R1,R2,C,R3 at
  G=4, R2,R1,C at G=4, R1,R2,C at G=8) gain nothing.
- A queue barrier in a later command buffer waits for all of the earlier one (−4 %); a fence doesn't (74.7 %).
- **Cost**: per encoder a fence wait or update costs what a queue barrier does (≈6.1–6.5 µs per one-group encoder,
  8 waits or 8 updates per encoder included).

So fences help, but only when the producer isn't queued behind the unrelated big work on the fragment side anyway.

## 2. Implementation (`M4DX_ENC_FENCE=1`, off by default; queue mode with LIST_CARRY and PRODUCER_NARROW)

- **FencePool** (per queue Encoder): a ring of 256 `MTLFence`s. Every app render encoder of a tailed list gets the
  next one (`Sync::pass`, era = allocation number) and updates it at its end after its vertex/object/mesh/fragment
  stages (`Sync::end`; the carried pass of #208 keeps it across lists). A fence can be waited for only while its
  slot still belongs to that encoder and its update has been encoded (`waitable`); otherwise the waiter falls back to
  the queue barrier. Encoding is in order on the queue thread, so an update always precedes its waits on the queue,
  across chunks (#210) and commits.
- **Producers** of a barrier's accesses (`Sync::fence_producers`), only where they are all known:
  - transition out of RENDER_TARGET / DEPTH_WRITE: the last pass that wrote the texture as an attachment since its
    last transition in this call (`writers`; a later pass writing it waited for earlier ones through the
    Fragment→Fragment attachment rule). No such pass: nothing to wait for, *if* every list of the call kept the
    table (`writers_all`; earlier calls are ordered by the ExecuteCommandLists barrier).
  - a UAV barrier (global: the wire drops pResource) or UAV → shader-read transition: the render encoders whose
    draws accessed UAVs since the last UAV/full barrier (`uav_encs`, with #214's UAV_TRACK), capped.
  - out of or into COPY_DEST/COPY_SOURCE with M4DX_COPY_NARROW off: every copy is a full-barrier transfer, so the
    render stages need no wait.
  - any other state (vertex/constant/SRV/COMMON → UAV, ...): the render encoders since the resource's last
    transition in this call (`trans`, era range), if there are at most M4DX_ENC_FENCE_MAX (default 8).
- **Consumers**: only the compute slot of the pending barrier (#216's per-kind slots) changes: its render 'after'
  stages become fence waits (`fwait`, deduplicated, capped), its non-render stages stay a queue barrier. The compute
  encoder that takes the slot waits on the fences (in an open encoder too, after the usual encoder barrier) and
  still passes the ordering on with its producer barrier (Dispatch→Dispatch), so later compute work is ordered
  transitively. Render consumers keep queue barriers (and the Fragment→Vertex-in-one-encoder rule is untouched).
- Fallbacks: unknown producers, aliasing barriers (global, All), a list without a tail (encoded at Close), too many
  producers, M4DX's own passes (full barrier; tables reset), other queues (fences are per queue), other barrier
  modes. With the flag off the code paths are those of the base: a 60-frame passlog of the base build and of this
  build with the flag off are identical after normalising handles (apart from the CPU-timing-dependent G/W/X
  lines and the interleaving of two queues' submissions).

## 3. HZD replay (hzd3)

Census (`tools/replay/barrier_census.py`, frames 20–39, per frame; the tool now counts fence waits `F`, fenced
barriers `f` and fence updates `g`):

| | base | ENC_FENCE (max 8) | ENC_FENCE_MAX=32 |
|---|---|---|---|
| compute encoders whose first wait includes V/F (of 26) | 20 | **11** | **8** |
| queue barriers on compute encoders waiting for V/F | 23 | 11 | 8 |
| compute encoders waiting for fences / fences waited | – | 15 / 57 | 16 / 130 |
| barriers whose compute part took fences | – | 440 | 448 |
| render encoders whose first wait includes Dispatch | 73 | 73 | 73 |

What is left with max 8 (`tools/replay/fence_attrib.py`, encoders per frame with an unfenced contribution): COMMON→UAV (4),
SRV→UAV (2), VERTEX_AND_CONSTANT_BUFFER→UAV (1), a list-start UAV barrier (1): write-after-read where more than 8
render encoders ran since the resource's last transition.

GPU time (ABBA rotation, `--no-images`, median of per-run medians over frames 5–59; vkd3d runs of other agents were
active on the machine during both A/Bs, same for all configs):

| run | config | GPU busy ms | vs base | span ms | CPU ms |
|---|---|---|---|---|---|
| A/B 1 (8 rounds) | base | 5.158 [5.009–5.172] | | 8.510 | 8.665 |
| | ENC_FENCE | 5.110 [5.083–5.119] | −0.9 % | 8.467 (−0.5 %) | 8.652 |
| | ENC_FENCE_MAX=32 | 5.104 [5.084–5.115] | −1.0 % | 8.456 (−0.6 %) | 8.620 |
| A/B 2 (12 rounds) | base | 5.163 [5.133–5.177] | | 8.516 | 8.689 |
| | ENC_FENCE | 5.108 [5.096–5.134] | **−1.1 %** | 8.499 (−0.2 %) | 8.657 |
| | ENC_FENCE_MAX=32 | 5.106 [5.095–5.126] | −1.1 % | 8.503 (−0.2 %) | 8.677 |
| | ENC_FENCE_MAX=4 | 5.112 [5.094–5.125] | −1.0 % | 8.515 (0.0 %) | 8.671 |

Metal System Trace (deferred, `metal_trace.py concurrency`/`summary`, 59-frame dense window, per frame; perf
states differ per run, so compare ratios):

| | perf state (Max) | busy | compute channel | compute alongside V/F | same CB | same CB / compute channel |
|---|---|---|---|---|---|---|
| base run 1 | 43 % | 5.615 | 1.393 | 0.137 | 0.131 | 9.4 % |
| base run 2 | 63 % | 5.202 | 1.290 | 0.129 | 0.124 | 9.6 % |
| ENC_FENCE run 1 | 63 % | 5.112 | 1.292 | 0.182 | **0.177** | 13.7 % |
| ENC_FENCE run 2 | 48 % | 5.473 | 1.380 | 0.196 | **0.190** | 13.8 % |

Images (one image run each): worst frame 0.0040 % of pixels changed vs base, within the replay's own
nondeterminism (base vs base 0.0026–0.0044 %, research/overlap2.md).

Same-command-buffer compute-next-to-render goes up ~45 % (0.13 → 0.18 ms per frame), and GPU busy drops ~1 %. It is
still far from D3DMetal's 1.49 ms on the M2 Pro: the microbenchmark shows why fences alone can't get there. A
producer pass that is queued behind big fragment work on the fragment pipe finishes only when that work does, so a
dispatch waiting for the producer's fence waits about as long as one waiting for all fragment work. Getting more
would need the producer passes to run earlier than the big passes (reordering, or putting compute on its own queue
with events), not finer waits.

## 4. Tests

`tests/sync/encfence.cpp` (`encfencetest.exe`, in tools/run-tests.sh), every step its own list, every scenario one
ExecuteCommandLists call split into several command buffers by M4DX_QUEUE_CHUNK: E1 RT→SRV texture read by a
dispatch (descriptor table) with unrelated slow passes before and after the producer; E2 UAV barrier after a
pixel-shader UAV write; E3 UAV→SRV; E4 write-after-read (PS reads a buffer at the end of a slow shader, dispatch
overwrites it after PS→UAV; fence path); E5 E4 with 10 unrelated passes (fallback path). The passlog of a run shows
every path taken (fence waits of 1, 2 and 3 fences, queue-barrier fallback in E5, 23 chunk commits).

## Reproducing

```
export M4DX_ENCODE_ASYNC=queue M4DX_UAV_TRACK=1 M4DX_LIST_CARRY=1 M4DX_PRODUCER_NARROW=1
M4DX_ENC_FENCE=1 M4DX_PASSLOG=pl.log m4dx-replay hzd3 out --no-images --uav-barriers
python3 tools/replay/barrier_census.py pl.log 20-39
```
