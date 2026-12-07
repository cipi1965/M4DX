<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Classic Metal vs Metal 4: synchronisation cost on Apple8 (m3vm4, topic `sync`)

**Question.** On the M2 Pro (Apple8) both Metal 4 stacks do ~22 % more GPU work per HZD frame than D3DMetal 3.0
(classic Metal). Is synchronisation (barriers, fences, dependency handling, cross-queue events) more expensive in
GPU time with Metal 4 than with classic Metal on Apple8? And which classic API would replace what M4DX emits?

**Short answer: no.** The same dependency, expressed the equivalent way, costs the same GPU time in both APIs on
the M2 Pro. Of the 25 matched pairs below:
- 16 are within ±3 %.
- 4 favour Metal 4:
  - an MTL4 fence is 14 % cheaper than an `MTLFence`;
  - a per-copy queue barrier is 5 % cheaper than a per-copy fence;
  - a cross-queue `MTLSharedEvent` hop is 30 % cheaper;
  - unsynchronised encoders overlap 3× more.
- Metal 4 costs more in 5, of which 3 are small:
  - render→compute→**vertex**-consumer chains (`rcv`): +6–10 %, about 2–5 µs per render↔compute boundary. This
    shows on the M2 Pro only and is noisy.
  - a same-queue `MTLEvent` hop: +6 %, about 1.5 µs, well inside that test's ~50 % spread.

The other 2 (c64 ×8.7, bl ×1.24) are the one large difference, which is structural, not a barrier cost:
- **Classic Metal merges back-to-back compute (and blit) encoders for free** when no `MTLFence` sits between them,
  with tracked or untracked resources. 64 dependent dispatches cost the same as one encoder, and the result is
  correct, so classic orders consecutive compute encoders implicitly.
- **Every Metal 4 compute encoder boundary costs ~10 µs unsynchronised and 16–20 µs with a queue barrier, producer
  barrier or MTL4 fence on the M2 Pro** (3–7 µs on the M5 Max).
- A classic `MTLFence` between those encoders costs the same as the MTL4 barrier: 19 µs, and the MTL4 fence is 14 %
  cheaper.

Classic's advantage applies only where compute encoders follow each other with nothing in between. M4DX already
keeps the dispatches of a list in one encoder, separated by encoder barriers, and those cost the same as classic
`memoryBarrierWithScope` or a serial encoder. So this can't explain a 22 % gap. Upper bound for HZD: well under
1 ms of GPU time per frame (see "What it means for M4DX").

Other findings:
- **Cross-queue `MTLSharedEvent` waits are cheaper on Metal 4** than on classic queues: 89.6 vs 128.7 µs per hop on
  the M2 Pro. A GPU-only `MTLEvent` hop is free in both APIs.
- **Mixing works.** Classic-made PSOs and resources run correctly in MTL4 encoders: every MTL4 arm here uses
  classic-made PSOs and the same buffers and textures. A classic queue and an MTL4 queue chained through
  `MTLEvent` or `MTLSharedEvent` gave correct results.
- **A Fragment→Fragment barrier inside one render pass is not honoured in either API**, on either GPU. Neither
  MTL4 `barrierAfterEncoderStages` nor classic `memoryBarrierWithScope:afterStages:beforeStages:` /
  `memoryBarrierWithResources:` makes a draw see another pixel's buffer write from an earlier draw of the same pass.
  The results are wrong, and the GPU time equals that of no barrier at all, so the barrier is effectively a no-op.
  M4DX's `Sync::in_pass` relies on this for PS→PS UAV dependencies. A split pass is correct in both APIs.

Machines:
- **M2 Pro 16-core GPU (Apple8), 32 GB, macOS 27.0.1.** GPU clock 1398 MHz, the top P-state, in every arm-round.
- **M5 Max 40-core GPU, macOS 27.2.1** (control column). GPU clock 1620 MHz in every arm-round.

Both machines ran the same binary, built on the M5 Max. No arm-round was dropped by the >10 % clock rule; the
clocks never differed. So the Mcycles ratios equal the µs ratios.

## Method

Tool: `bench/syncbench.m`; build and run lines are in its header. It is self-contained Objective-C, with
`bench/gpufreq.h` for the clock.

**Tests.** Each test is one dependency pattern. An "instance" is the unit the µs column is per.

| test | instance |
|---|---|
| c64 | 64 dependent small dispatches: 2048 threads, 32-step LCG; every thread reads another thread's output of the previous dispatch |
| c8 | 8 dependent large dispatches: 1M threads, 128 steps |
| rr | 8 render passes, 1920×1080 R32Uint; each pass's fragment shader reads (`texture.read`) two texels of the target the previous pass wrote, one of them at another pixel |
| rcv | 4 rounds of dispatch → render pass, 1024×1024. The dispatch reads the render target; the pass's **vertex** shader reads the dispatch's buffer (64×64 instanced quads); the next dispatch reads the target again |
| rcf | the same, with the **fragment** shader reading the buffer |
| ip | 16 dependent draws in **one** render pass, 512×512: each fragment writes a buffer that the next draw reads at another pixel |
| bl | 32 dependent 4 MB buffer copies, each copying the previous copy's output to a shifted offset |
| ov | 16 **independent** narrow dispatches (4 threadgroups, long ALU loop): can they overlap? |
| ovrc | an independent full-screen render pass and a narrow dispatch: can they overlap? |
| ev | 192 dependent small dispatches, one command buffer each, chained by queue-level sync. µs per hop = the hop's work plus the sync latency |

**Same work in every arm.** Within a test, every arm runs the same shaders on the same data. Only how the
dependency is expressed changes:
- classic:
  - tracked resources with automatic hazard tracking;
  - untracked resources with `MTLFence` update/wait;
  - `memoryBarrierWithScope:` / `memoryBarrierWithResources:` in concurrent compute encoders, and their render
    variants;
  - serial vs concurrent dispatch type;
  - blit encoders.
- MTL4:
  - `barrierAfterQueueStages:beforeStages:` (consumer);
  - `barrierAfterStages:beforeQueueStages:` (producer);
  - `barrierAfterEncoderStages:`, with stage choices Dispatch, Dispatch|Blit, Blit, Fragment, Vertex|Fragment
    and All;
  - MTL4 fences;
  - separate encoders with and without barriers;
  - the exact combination M4DX emits (`queue.rs` `Sync`).

  The MTL4 arms bind through `MTL4ArgumentTable`s and use a residency set.

**Correctness.** Before timing, each arm runs 2 instances from a reset state, and its output (buffer, or render
target read back) is compared bit-for-bit with a CPU reference. "[floor]" arms have no synchronisation. They are
timing floors and may give wrong results; most do, which shows the tests detect a missing dependency. Every other
arm gave the reference result on both GPUs, except the in-pass barrier arms of `ip` (see above).

**Timing.**
- Each sample is a 20 ms ALU heater, then 5 command buffers of M instances each. All are encoded before any is
  committed, then committed back to back.
- Each command buffer waits for the previous one through a queue-level `MTLEvent`, so they never overlap; the
  bench checked this and counted 0 overlaps. Classic puts the wait in its own empty command buffer; MTL4 puts it
  between commits.
- A command buffer's GPU time is its own `GPUEndTime - GPUStartTime`: `MTLCommandBuffer` for classic,
  `MTL4CommitFeedback` for MTL4.
- A sample is the median of command buffers 1–4, divided by M. M is calibrated per test so that a command buffer
  takes ~8 ms.
- MHz is the IOReport GPU P-state residency over the measured command buffers (`gpufreq.h`).
- Arms are interleaved in forward and reverse order (ABBA) over the rounds:
  - main run: 11 rounds;
  - `rcv` and `ev`: a separate 21-round run, since they are the noisiest. `ev` takes the median of 3 samples per
    round, each heater-gated.
- Reported: the median over rounds. Mcycles per instance = µs × MHz / 10⁶.

**What an early version got wrong, so it isn't repeated:**
- With command buffers queued back to back and no gate, an MTL4 queue (and a classic queue with untracked
  resources) runs consecutive command buffers **concurrently** when nothing orders them. The first version timed
  the span over 4 command buffers and reported, for example, a fully serial chain as 4× faster. Gating every timed
  command buffer fixed it.
- An ungated heater in front of a short event chain inflated `ev` the same way.

Raw data, one row per arm per round (`ok` = correctness check):
- `bench/results/m2pro-2026-12-07-syncbench.csv` and `bench/results/m5max-2026-12-07-syncbench.csv`: main run, 11
  rounds.
- `bench/results/*-2026-12-07-syncbench-rcv-ev.csv`: the `rcv`/`ev` run, 21 rounds.

The main run's `ev` rows had the ungated heater and are left out of the files.

## Key results: classic drop-in vs Metal 4, matched pairs

µs per instance (per hop for `ev`) and Mcycles per instance. The ratio is MTL4 / classic in Mcycles: **>1 means
Metal 4 costs more**. The M2 Pro is the Apple8 column; the M5 Max is the control. Run-to-run spread (max − min over
rounds) is ≤ 8 % for most rows. It is 12–40 % for `rcv`, 20–60 % for the encoder-per-dispatch `c64` arms and
~50 % for `ev`. Treat ratios within ±5 % there as equal.

| test | pattern | classic arm | MTL4 arm | M2 Pro classic µs / Mcyc | M2 Pro MTL4 µs / Mcyc | M2 Pro MTL4/classic | M5 Max classic µs | M5 Max MTL4 µs | M5 Max MTL4/classic |
|---|---|---|---|---|---|---|---|---|---|
| c64 | 1 encoder, barrier between dispatches | untracked, concurrent + memoryBarrierWithScope:Buffers | 1 encoder + encoder barrier + queue barrier (M4DX after a UAV barrier) | 169.1 / 0.236 | 167.7 / 0.234 | **0.99** | 116.6 | 106.9 | 0.92 |
| c64 | 1 encoder, always ordered | untracked, 1 serial encoder | 1 encoder + encoder barrier Dispatch->Dispatch | 164.7 / 0.230 | 164.5 / 0.230 | **1.00** | 105.9 | 106.4 | 1.00 |
| c64 | encoder per dispatch, fence | untracked, encoder per dispatch + MTLFence | encoder per dispatch + MTL4 fence | 1384.4 / 1.935 | 1189.7 / 1.663 | **0.86** | 563.8 | 443.4 | 0.79 |
| c64 | encoder per dispatch, auto vs queue barrier | tracked, encoder per dispatch (automatic) | encoder per dispatch + queue barrier (consumer) | 165.7 / 0.232 | 1449.0 / 2.026 | **8.74** | 105.5 | 542.4 | 5.14 |
| c8 | 1 encoder, barrier between dispatches | untracked, concurrent + memoryBarrierWithScope:Buffers | 1 encoder + encoder barrier + queue barrier (M4DX after a UAV barrier) | 2653.3 / 3.709 | 2655.0 / 3.712 | **1.00** | 784.2 | 782.2 | 1.00 |
| c8 | encoder per dispatch, fence | untracked, encoder per dispatch + MTLFence | encoder per dispatch + MTL4 fence | 2668.8 / 3.731 | 2667.3 / 3.729 | **1.00** | 788.7 | 787.7 | 1.00 |
| c8 | encoder per dispatch, auto vs queue barrier | tracked, encoder per dispatch (automatic) | encoder per dispatch + queue barrier (consumer) | 2655.6 / 3.713 | 2670.2 / 3.733 | **1.01** | 784.2 | 793.4 | 1.01 |
| rr | fence vs M4DX consumer+producer | untracked + MTLFence (wait before Fragment) | M4DX: consumer F->F + producer V\|F->F | 1748.6 / 2.445 | 1756.8 / 2.456 | **1.00** | 1282.3 | 1284.5 | 1.00 |
| rr | auto vs queue barrier F->F | tracked (automatic) | queue barrier Fragment->Fragment (consumer) | 1757.5 / 2.457 | 1743.7 / 2.438 | **0.99** | 1283.4 | 1283.7 | 1.00 |
| rcv | fence vs M4DX consumer+producer | untracked + MTLFence (render waits before Vertex) | M4DX: consumer + producer barriers | 290.4 / 0.406 | 309.0 / 0.432 | **1.06** | 126.0 | 125.1 | 0.99 |
| rcv | fence vs MTL4 fence | untracked + MTLFence (render waits before Vertex) | MTL4 fences | 290.4 / 0.406 | 294.4 / 0.412 | **1.01** | 126.0 | 126.5 | 1.00 |
| rcv | auto vs queue barriers | tracked (automatic) | queue barriers (consumer; render waits Vertex\|Fragment) | 281.0 / 0.393 | 309.9 / 0.433 | **1.10** | 125.8 | 127.1 | 1.01 |
| rcf | fence vs M4DX consumer+producer | untracked + MTLFence (render waits before Fragment) | M4DX: consumer + producer barriers | 305.9 / 0.428 | 305.0 / 0.426 | **1.00** | 106.9 | 105.5 | 0.99 |
| rcf | wait at Vertex: fence vs All->All | untracked + MTLFence (render waits before Vertex) | queue barriers All->All (consumer) | 393.7 / 0.550 | 390.7 / 0.546 | **0.99** | 148.9 | 146.2 | 0.98 |
| ip | in-pass F->F barrier (both WRONG) | 1 pass + memoryBarrierWithScope:Buffers F->F | 1 pass + M4DX in_pass (queue F->F + encoder F->F) | 190.9 / 0.267 | 190.9 / 0.267 | **1.00** | 72.4 | 72.4 | 1.00 |
| ip | pass per draw, fence vs queue barrier | untracked, pass per draw + MTLFence F->F | pass per draw + queue barrier F->F | 662.0 / 0.925 | 683.2 / 0.955 | **1.03** | 217.8 | 246.8 | 1.13 |
| bl | 1 encoder | tracked, 1 blit encoder (automatic) | 1 encoder + M4DX transfer_continue (enc D\|B->D\|B + queue All->All) | 663.8 / 0.928 | 663.2 / 0.927 | **1.00** | 119.2 | 120.7 | 1.01 |
| bl | encoder per copy, fence vs queue barrier | untracked, blit encoder per copy + MTLFence | encoder per copy + queue barrier Blit->Blit | 870.6 / 1.217 | 825.9 / 1.155 | **0.95** | 269.5 | 252.2 | 0.94 |
| bl | encoder per copy, auto vs queue barrier | tracked, blit encoder per copy (automatic) | encoder per copy + queue barrier Blit->Blit | 665.9 / 0.931 | 825.9 / 1.155 | **1.24** | 119.1 | 252.2 | 2.12 |
| ov | 1 encoder, no barrier (overlap) | untracked, 1 concurrent encoder | 1 encoder, no barrier | 243.2 / 0.340 | 249.6 / 0.349 | **1.03** | 53.9 | 53.9 | 1.00 |
| ov | encoder per dispatch, no sync (overlap) | untracked, encoder per dispatch | encoder per dispatch, no barrier | 7021.4 / 9.816 | 2350.6 / 3.286 | **0.33** | 3425.2 | 1149.2 | 0.34 |
| ovrc | render + compute, no sync (overlap) | untracked, no sync | no sync | 410.9 / 0.574 | 411.0 / 0.575 | **1.00** | 158.4 | 158.3 | 1.00 |
| ev | 2 queues, MTLSharedEvent (µs/hop) | C 2 queues, MTLSharedEvent | M 2 queues, MTLSharedEvent | 128.7 / 0.180 | 89.6 / 0.125 | **0.70** | 133.3 | 35.1 | 0.26 |
| ev | 2 queues, MTLEvent (µs/hop) | C 2 queues, MTLEvent | M 2 queues, MTLEvent | 24.1 / 0.034 | 24.4 / 0.034 | **1.01** | 13.3 | 13.8 | 1.04 |
| ev | 1 queue, MTLEvent (µs/hop) | C 1 queue, MTLEvent signal+wait | M 1 queue, MTLEvent signal+wait | 23.8 / 0.033 | 25.3 / 0.035 | **1.06** | 13.8 | 13.4 | 0.97 |

### Per extra boundary (from the full tables), µs

Each figure is the cost of one more boundary of the given kind, measured against the same chain kept in one
encoder.

| boundary | M2 Pro | M5 Max |
|---|---|---|
| classic compute encoder, tracked (automatic) or untracked without sync | **~0** (merged) | ~0 |
| classic compute encoder + `MTLFence` | 19.4 | 7.3 |
| MTL4 compute encoder, no sync (wrong result, floor) | 10.0 | 3.3 |
| MTL4 compute encoder + consumer queue barrier | 20.4 | 6.9 |
| MTL4 compute encoder + producer barrier | 16.7 | 5.4 |
| MTL4 compute encoder + MTL4 fence | 16.3 | 5.3 |
| classic blit encoder, tracked (automatic) | **~0** (merged) | ~0 |
| classic blit encoder + `MTLFence` | 6.7 | 4.8 |
| MTL4 compute encoder per copy + queue barrier | 5.2 | 4.2 |
| barrier inside one compute encoder, any API, any stage mask (Dispatch, Dispatch\|Blit, All; +queue barrier) | 2.2–2.3 (vs no barrier, includes the serialisation) | 1.3–1.5 |
| render↔compute boundary, MTL4 (M4DX consumer+producer) minus classic `MTLFence` (`rcv`) | +2.3 (21 rounds) / +3.7 (11 rounds) | ~0 |
| render pass split per draw, MTL4 queue barrier minus classic fence (`ip`) | +1.4 per pass | +1.9 |
| cross-queue hop, `MTLSharedEvent`, over the same hop with `MTLEvent` | classic +105, MTL4 +65 | classic +120, MTL4 +21 |

## Per test

- **c64 / c8 (compute→compute).**
  - In one encoder, all of these cost the same, ±3 %:
    - classic serial encoder;
    - classic concurrent encoder + `memoryBarrierWithScope:`/`WithResources:`;
    - MTL4 encoder barrier, with any stage mask;
    - M4DX's encoder barrier + queue barrier.
  - The M5 Max shows classic `memoryBarrier` +10 % over a serial encoder; the M2 Pro doesn't.
  - Stage choice (Dispatch, Dispatch|Blit, All) makes no difference.
  - One encoder per dispatch:
    - Classic is free when tracked, and also when untracked with no sync. Its consecutive compute encoders run in
      order (correct results), the same as a serial encoder.
    - MTL4 pays per encoder (table above). Without a barrier, MTL4 encoders overlap and give wrong results.
    - Classic with `MTLFence` pays as much as MTL4, so the fence breaks the merge.
  - Large dispatches (c8) hide all of this: everything is within 1 %.
- **rr (render→render, sample the previous target).**
  - All equal, ±1 %.
  - Stage choice matters the same way in both APIs. Waiting at Vertex instead of Fragment costs +2–3 %, both for
    a classic fence `beforeStages:Vertex` and for an MTL4 `F→V|F` barrier.
  - A producer barrier only, an MTL4 fence, and M4DX's consumer+producer all equal the classic fence.
- **rcv (vertex consumer).**
  - MTL4 +6–10 % on the M2 Pro (2–5 µs per boundary). Both runs agree in direction: 11 rounds +9–12 %, 21 rounds
    +6–10 %. The spread is wide, 12–56 %.
  - MTL4 fences are closest to classic (+1 % / +3 %).
  - No difference on the M5 Max.
  - Without sync, MTL4 overlaps the passes more than classic does: floor 208 vs 248 µs.
- **rcf (fragment consumer).**
  - All equal, ±1 %.
  - Narrow stages matter equally in both APIs. Making the render pass wait at Vertex costs +28 % in both: classic
    fence `beforeStages:Vertex` 394 µs, MTL4 All→All 391 µs, against 305 µs at Fragment. M4DX's narrow barriers
    (`Sync` stage narrowing) already capture this.
- **ip (draw→draw inside a pass).**
  - All in-pass barriers are wrong and free, in both APIs.
  - The correct form is a pass split. MTL4 queue barrier: 683 µs; classic fence: 662 µs; classic tracked: 676 µs.
    That is MTL4 +1–3 % (M5 Max +13 %, with a wide spread).
- **bl (copy→copy).**
  - In one encoder, all equal: classic tracked or untracked blit encoder, MTL4 Blit→Blit, M4DX
    `transfer_continue`.
  - An untracked classic blit encoder with no sync gave correct results; its copies run in order.
  - One encoder per copy: classic tracked is free (merged). The classic fence costs 5 % more than the MTL4 queue
    barrier.
- **ov (independent dispatches).**
  - These overlap fully (~29×) and equally in both APIs:
    - a classic **concurrent** encoder;
    - an MTL4 encoder without barriers.
  - A classic serial encoder, and **classic separate compute encoders even when untracked**, never overlap. They
    run fully serial: 7.0 ms.
  - MTL4 separate encoders without barriers overlap partially: 2.35 ms, 3×.
  - So classic can't overlap independent dispatches across encoders. MTL4 can.
- **ovrc (independent render + compute).**
  - Untracked classic and MTL4 without sync overlap the same (2.4×).
  - Tracked classic serialises them, though they share no resource: 954 vs 411 µs.
- **ev (cross-queue).**
  - `MTLEvent` signal+wait costs nothing measurable over the hop itself (22–25 µs per command buffer + small
    dispatch on the M2 Pro) in both APIs, on one queue or across two.
  - The `MTLSharedEvent` across queues adds ~105 µs per hop on classic queues and ~65 µs on MTL4 queues (M5 Max:
    120 vs 21).
  - Mixed classic↔MTL4 queues work (correct results): `MTLEvent` ~free, `MTLSharedEvent` 87 µs per hop.

## What M4DX emits today, and the classic drop-in

From `src/unix/src/queue.rs` (`Sync`, `barrier()`, `encode_ecl_barrier`, `encode_tail_barrier`) and
`timestamps.rs`.

| M4DX (MTL4) | where | classic drop-in | cost vs drop-in on the M2 Pro |
|---|---|---|---|
| `barrierAfterEncoderStages(Dispatch\|Blit → Dispatch)` between dispatches of one compute encoder, plus the `emit` queue barrier (SHADERS → Dispatch\|Blit) | `Sync::app_continue` + `emit`, after a D3D12 UAV/transition barrier between dispatches | concurrent compute encoder + `memoryBarrierWithScope:MTLBarrierScopeBuffers\|Textures` (or `WithResources:`) at the same points. A serial encoder is equivalent only if every dispatch pair needs a barrier, and it loses overlap where D3D12 has none | equal (0.99) |
| consumer `barrierAfterQueueStages(after, before)` at encoder start + producer `barrierAfterStages(stages, beforeQueueStages:)` at the end | `Sync::emit` / `Sync::end`, around every encoder that takes a D3D12 barrier (229 Q + 187 P per HZD frame) | untracked resources + `MTLFence`: `updateFence:afterStages:` (producer stages) at the end of the producing encoder, `waitForFence:beforeStages:` (narrow consumer stages) at the start of the consumer. A fence orders only the encoders that update it. barrier_sources.md found every remaining barrier waits for the encoder right before it, so one fence chain would do | render→render, render→compute→fragment, copies: equal or MTL4 cheaper. render→compute→vertex: MTL4 +6–10 %. Compute→compute with no render in between: classic's drop-in costs the same as MTL4 (19 vs 16–20 µs per boundary). Only classic **without** a fence (tracked resources) is free |
| `barrierAfterQueueStages(Fragment→Fragment)` + `barrierAfterEncoderStages(Fragment→Fragment)` inside an open pass | `Sync::in_pass` (9 per HZD frame) | render `memoryBarrierWithScope:afterStages:Fragment beforeStages:Fragment` | equal and **both not honoured** for cross-pixel UAV dependencies. The correct drop-in is a pass split + fence, equal to MTL4's split + queue barrier (+3 %) |
| `barrierAfterEncoderStages(Dispatch\|Blit → Dispatch\|Blit)` + All→All queue barrier | `Sync::transfer_continue`: copies in the compute encoder | a classic blit encoder per copy run (classic copies need a blit encoder). With tracked resources or no fence, consecutive blit encoders merge for free | equal in one encoder. Per copy, MTL4 is 5 % cheaper than fence-synced classic but costs 5 µs more than a merged tracked blit encoder |
| empty compute encoder with All→Dispatch\|Blit queue barrier + producer barrier | `encode_ecl_barrier` (8.5 per frame), `encode_tail_barrier` | an `MTLFence` wait on the first encoder of the list (no extra encoder) | an extra MTL4 compute-encoder boundary: ~16–20 µs on the M2 Pro (c64 per-encoder rows). Measured only as part of c64, not on its own |
| `MTL4CommandQueue signalEvent/waitForEvent` with an `MTLSharedEvent` (D3D12 fence timeline, `Queue::wait_gpu`) | `ID3D12CommandQueue::Signal/Wait` | `encodeSignalEvent/encodeWaitForEvent` on a classic queue | **MTL4 is cheaper**: 65 vs 105 µs per cross-queue hop. On either API a GPU-only `MTLEvent` hop is free |

## What it means for M4DX

- **Synchronisation is not where Apple8's 22 % comes from.** For every pattern M4DX emits, the classic equivalent
  costs the same within a few percent. Some are dearer, for example `MTLFence` vs MTL4 fence, and `MTLSharedEvent`
  waits.
- **Classic's only real advantage is implicit merging of back-to-back compute/blit encoders** that have no fence
  between them.
  - On the M2 Pro, each MTL4 compute encoder boundary costs 10–20 µs. Classic pays nothing when it can merge.
  - Upper bound for HZD: M4DX emits 47 compute encoders plus 8.5 ECL barrier encoders per frame
    (barrier_sources.md). Even if every one of them were back-to-back with another compute encoder (most aren't:
    they sit between render passes), that is ≤ ~56 × 20 µs ≈ 1.1 ms per frame.
  - The render↔compute boundaries in `rcv` add at most 2–5 µs each, about 0.2–0.5 ms for ~100 boundaries.
  - Both are well below a 22 % frame gap, and are M2 Pro only.
- **What M4DX could adopt, without classic Metal:**
  1. Don't open a new compute encoder where the previous encoder is also compute. Continue it with an encoder
     barrier instead: `app_continue` already does this within a list. Fold the ECL and tail barrier encoders into
     the next or previous compute encoder where there is one. That removes 16–20 µs per boundary on the M2 Pro.
     The MTL4 consumer queue barrier can't be placed mid-encoder for earlier encoders, so this only applies where
     the previous encoder is compute.
  2. Use a GPU-only `MTLEvent` for queue→queue waits whose value the CPU never reads. It saves ~65 µs per
     cross-queue wait on the M2 Pro, but HZD has ~1 Wait per frame (native counts), so this is minor.
  3. `Sync::in_pass` Fragment→Fragment barriers don't make cross-pixel UAV writes visible within a pass, on either
     API. If correctness matters for such a case, split the pass. It costs ~1.4 µs per split on the M2 Pro.
- **Could M4DX use classic Metal for some of it? Yes, mechanically:**
  - classic-made PSOs run in MTL4 encoders (every MTL4 arm here uses them);
  - resources are shared;
  - a classic queue and an MTL4 queue can be chained in one frame with `MTLEvent` (free) or `MTLSharedEvent`
    (~87 µs per hop on the M2 Pro).

  But there's nothing to gain for synchronisation. The one classic win, free encoder merging, can be had in MTL4
  by not splitting the encoder. Moving work to a classic queue would also add a cross-API hop per dependency.

## Caveats

- Synthetic patterns: they isolate the API cost, not HZD's mix. `rcv` and the encoder-per-dispatch arms are noisy
  (spread 12–60 %); their medians over 11 and 21 rounds agree in direction.
- The classic merge result is inferred from GPU time plus correct results: 64 consecutive compute encoders cost
  the same as one encoder. Whether the driver literally merges them isn't observable here.
- One binary built on the M5 Max (macOS 27.2.1 SDK), run on the M2 Pro (macOS 27.0.1).
- The `ev` hop time includes a command buffer and a small dispatch (~22–25 µs on the M2 Pro). Compare differences
  between arms, not absolute values.

## Full results

µs per instance (per hop for `ev`), Mcycles per instance, run-to-run spread on the M2 Pro (max − min over rounds,
% of median). "correct" = the 2-instance output matched the CPU reference on both GPUs.
- Main run: 11 rounds.
- `rcv` and `ev`: 21 rounds.

#### c64  (M2 Pro M=47, M5 Max M=55)

| arm | API | correct | M2 Pro µs | M2 Pro Mcyc | M2 Pro spread | M5 Max µs | M5 Max Mcyc |
|---|---|---|---|---|---|---|---|
| tracked, 1 serial encoder (automatic) | classic | yes | 164.4 | 0.230 | 7 % | 105.3 | 0.171 |
| tracked, encoder per dispatch (automatic) | classic | yes | 165.7 | 0.232 | 25 % | 105.5 | 0.171 |
| untracked, 1 serial encoder | classic | yes | 164.7 | 0.230 | 8 % | 105.9 | 0.172 |
| untracked, concurrent + memoryBarrierWithScope:Buffers | classic | yes | 169.1 | 0.236 | 17 % | 116.6 | 0.189 |
| untracked, concurrent + memoryBarrierWithResources | classic | yes | 168.7 | 0.236 | 5 % | 117.0 | 0.190 |
| untracked, encoder per dispatch + MTLFence | classic | yes | 1384.4 | 1.935 | 26 % | 563.8 | 0.913 |
| untracked, concurrent, no barrier [floor] | classic | no (floor) | 23.0 | 0.032 | 18 % | 22.8 | 0.037 |
| untracked, encoder per dispatch, no sync [floor] | classic | yes | 164.3 | 0.230 | 14 % | 106.8 | 0.173 |
| 1 encoder + encoder barrier Dispatch->Dispatch | mtl4 | yes | 164.5 | 0.230 | 6 % | 106.4 | 0.172 |
| 1 encoder + encoder barrier Dispatch\|Blit->Dispatch (M4DX app_continue) | mtl4 | yes | 165.5 | 0.231 | 8 % | 106.4 | 0.172 |
| 1 encoder + encoder barrier All->All | mtl4 | yes | 163.6 | 0.229 | 5 % | 106.6 | 0.173 |
| 1 encoder + encoder barrier + queue barrier (M4DX after a UAV barrier) | mtl4 | yes | 167.7 | 0.234 | 21 % | 106.9 | 0.173 |
| encoder per dispatch + queue barrier (consumer) | mtl4 | yes | 1449.0 | 2.026 | 51 % | 542.4 | 0.879 |
| encoder per dispatch + producer barrier | mtl4 | yes | 1215.7 | 1.700 | 32 % | 444.0 | 0.719 |
| encoder per dispatch + MTL4 fence | mtl4 | yes | 1189.7 | 1.663 | 20 % | 443.4 | 0.718 |
| 1 encoder, no barrier [floor] | mtl4 | no (floor) | 25.5 | 0.036 | 22 % | 22.8 | 0.037 |
| encoder per dispatch, no sync [floor] | mtl4 | no (floor) | 793.1 | 1.109 | 6 % | 314.7 | 0.510 |

#### c8  (M2 Pro M=3, M5 Max M=10)

| arm | API | correct | M2 Pro µs | M2 Pro Mcyc | M2 Pro spread | M5 Max µs | M5 Max Mcyc |
|---|---|---|---|---|---|---|---|
| tracked, 1 serial encoder (automatic) | classic | yes | 2652.3 | 3.708 | 2 % | 779.6 | 1.263 |
| tracked, encoder per dispatch (automatic) | classic | yes | 2655.6 | 3.713 | 2 % | 784.2 | 1.270 |
| untracked, 1 serial encoder | classic | yes | 2653.9 | 3.710 | 3 % | 781.6 | 1.266 |
| untracked, concurrent + memoryBarrierWithScope:Buffers | classic | yes | 2653.3 | 3.709 | 2 % | 784.2 | 1.270 |
| untracked, concurrent + memoryBarrierWithResources | classic | yes | 2654.7 | 3.711 | 1 % | 782.6 | 1.268 |
| untracked, encoder per dispatch + MTLFence | classic | yes | 2668.8 | 3.731 | 2 % | 788.7 | 1.278 |
| untracked, concurrent, no barrier [floor] | classic | yes | 2616.3 | 3.658 | 4 % | 762.8 | 1.236 |
| untracked, encoder per dispatch, no sync [floor] | classic | yes | 2652.5 | 3.708 | 3 % | 782.8 | 1.268 |
| 1 encoder + encoder barrier Dispatch->Dispatch | mtl4 | yes | 2652.8 | 3.709 | 2 % | 780.7 | 1.265 |
| 1 encoder + encoder barrier Dispatch\|Blit->Dispatch (M4DX app_continue) | mtl4 | yes | 2652.4 | 3.708 | 2 % | 782.8 | 1.268 |
| 1 encoder + encoder barrier All->All | mtl4 | yes | 2652.7 | 3.708 | 3 % | 780.8 | 1.265 |
| 1 encoder + encoder barrier + queue barrier (M4DX after a UAV barrier) | mtl4 | yes | 2655.0 | 3.712 | 3 % | 782.2 | 1.267 |
| encoder per dispatch + queue barrier (consumer) | mtl4 | yes | 2670.2 | 3.733 | 3 % | 793.4 | 1.285 |
| encoder per dispatch + producer barrier | mtl4 | yes | 2669.3 | 3.732 | 1 % | 786.4 | 1.274 |
| encoder per dispatch + MTL4 fence | mtl4 | yes | 2667.3 | 3.729 | 2 % | 787.7 | 1.276 |
| 1 encoder, no barrier [floor] | mtl4 | yes | 2619.0 | 3.661 | 1 % | 757.9 | 1.228 |
| encoder per dispatch, no sync [floor] | mtl4 | no (floor) | 2605.9 | 3.643 | 1 % | 761.7 | 1.234 |

#### rr  (M2 Pro M=5, M5 Max M=6)

| arm | API | correct | M2 Pro µs | M2 Pro Mcyc | M2 Pro spread | M5 Max µs | M5 Max Mcyc |
|---|---|---|---|---|---|---|---|
| tracked (automatic) | classic | yes | 1757.5 | 2.457 | 3 % | 1283.4 | 2.079 |
| untracked + MTLFence (wait before Fragment) | classic | yes | 1748.6 | 2.445 | 3 % | 1282.3 | 2.077 |
| untracked + MTLFence (wait before Vertex) | classic | yes | 1799.6 | 2.516 | 5 % | 1326.7 | 2.149 |
| untracked, no sync [floor] | classic | yes | 1742.5 | 2.436 | 6 % | 1282.6 | 2.078 |
| queue barrier Fragment->Fragment (consumer) | mtl4 | yes | 1743.7 | 2.438 | 5 % | 1283.7 | 2.080 |
| queue barrier Fragment->Vertex\|Fragment (consumer) | mtl4 | yes | 1789.4 | 2.502 | 4 % | 1325.3 | 2.147 |
| M4DX: consumer F->F + producer V\|F->F | mtl4 | yes | 1756.8 | 2.456 | 5 % | 1284.5 | 2.081 |
| producer barrier F->F only | mtl4 | yes | 1762.8 | 2.464 | 3 % | 1282.6 | 2.078 |
| MTL4 fence (Fragment) | mtl4 | yes | 1762.8 | 2.464 | 3 % | 1280.3 | 2.074 |
| no sync [floor] | mtl4 | no (floor) | 1739.8 | 2.432 | 6 % | 1273.8 | 2.064 |

#### rcv  (M2 Pro M=44, M5 Max M=61)

| arm | API | correct | M2 Pro µs | M2 Pro Mcyc | M2 Pro spread | M5 Max µs | M5 Max Mcyc |
|---|---|---|---|---|---|---|---|
| tracked (automatic) | classic | yes | 281.0 | 0.393 | 26 % | 125.8 | 0.204 |
| untracked + MTLFence (render waits before Vertex) | classic | yes | 290.4 | 0.406 | 29 % | 126.0 | 0.204 |
| untracked, no sync [floor] | classic | no (floor) | 248.4 | 0.347 | 31 % | 91.9 | 0.149 |
| queue barriers (consumer; render waits Vertex\|Fragment) | mtl4 | yes | 309.9 | 0.433 | 42 % | 127.1 | 0.206 |
| queue barriers All->All (consumer) | mtl4 | yes | 291.9 | 0.408 | 41 % | 126.1 | 0.204 |
| M4DX: consumer + producer barriers | mtl4 | yes | 309.0 | 0.432 | 40 % | 125.1 | 0.203 |
| producer barriers only | mtl4 | yes | 306.1 | 0.428 | 43 % | 126.2 | 0.204 |
| MTL4 fences | mtl4 | yes | 294.4 | 0.412 | 56 % | 126.5 | 0.205 |
| no sync [floor] | mtl4 | no (floor) | 208.7 | 0.292 | 30 % | 96.5 | 0.156 |

#### rcf  (M2 Pro M=25, M5 Max M=84)

| arm | API | correct | M2 Pro µs | M2 Pro Mcyc | M2 Pro spread | M5 Max µs | M5 Max Mcyc |
|---|---|---|---|---|---|---|---|
| tracked (automatic) | classic | yes | 305.7 | 0.427 | 1 % | 106.7 | 0.173 |
| untracked + MTLFence (render waits before Fragment) | classic | yes | 305.9 | 0.428 | 1 % | 106.9 | 0.173 |
| untracked + MTLFence (render waits before Vertex) | classic | yes | 393.7 | 0.550 | 3 % | 148.9 | 0.241 |
| untracked, no sync [floor] | classic | no (floor) | 276.3 | 0.386 | 2 % | 88.3 | 0.143 |
| queue barriers (consumer; render waits Fragment) | mtl4 | yes | 305.0 | 0.426 | 1 % | 106.8 | 0.173 |
| queue barriers All->All (consumer) | mtl4 | yes | 390.7 | 0.546 | 3 % | 146.2 | 0.237 |
| M4DX: consumer + producer barriers | mtl4 | yes | 305.0 | 0.426 | 1 % | 105.5 | 0.171 |
| producer barriers only | mtl4 | yes | 305.1 | 0.427 | 3 % | 106.2 | 0.172 |
| MTL4 fences | mtl4 | yes | 305.3 | 0.427 | 1 % | 105.1 | 0.170 |
| no sync [floor] | mtl4 | no (floor) | 268.2 | 0.375 | 3 % | 88.4 | 0.143 |

#### ip  (M2 Pro M=39, M5 Max M=94)

| arm | API | correct | M2 Pro µs | M2 Pro Mcyc | M2 Pro spread | M5 Max µs | M5 Max Mcyc |
|---|---|---|---|---|---|---|---|
| 1 pass + memoryBarrierWithScope:Buffers F->F | classic | **no** | 190.9 | 0.267 | 7 % | 72.4 | 0.117 |
| 1 pass + memoryBarrierWithResources F->F | classic | **no** | 190.9 | 0.267 | 10 % | 72.0 | 0.117 |
| tracked, pass per draw (automatic) | classic | yes | 675.7 | 0.945 | 3 % | 217.5 | 0.352 |
| untracked, pass per draw + MTLFence F->F | classic | yes | 662.0 | 0.925 | 6 % | 217.8 | 0.353 |
| 1 pass, no barrier [floor] | classic | no (floor) | 190.9 | 0.267 | 17 % | 72.4 | 0.117 |
| 1 pass + encoder barrier Fragment->Fragment | mtl4 | **no** | 190.9 | 0.267 | 7 % | 72.2 | 0.117 |
| 1 pass + encoder barrier Vertex\|Fragment->Vertex\|Fragment | mtl4 | **no** | 190.9 | 0.267 | 4 % | 73.8 | 0.120 |
| 1 pass + encoder barrier All->All | mtl4 | **no** | 190.9 | 0.267 | 1 % | 72.6 | 0.118 |
| 1 pass + M4DX in_pass (queue F->F + encoder F->F) | mtl4 | **no** | 190.9 | 0.267 | 9 % | 72.4 | 0.117 |
| pass per draw + queue barrier F->F | mtl4 | yes | 683.2 | 0.955 | 6 % | 246.8 | 0.400 |

#### bl  (M2 Pro M=12, M5 Max M=59)

| arm | API | correct | M2 Pro µs | M2 Pro Mcyc | M2 Pro spread | M5 Max µs | M5 Max Mcyc |
|---|---|---|---|---|---|---|---|
| tracked, 1 blit encoder (automatic) | classic | yes | 663.8 | 0.928 | 12 % | 119.2 | 0.193 |
| untracked, 1 blit encoder (no explicit sync) | classic | yes | 665.1 | 0.930 | 5 % | 120.7 | 0.196 |
| tracked, blit encoder per copy (automatic) | classic | yes | 665.9 | 0.931 | 7 % | 119.1 | 0.193 |
| untracked, blit encoder per copy + MTLFence | classic | yes | 870.6 | 1.217 | 3 % | 269.5 | 0.437 |
| 1 encoder + encoder barrier Blit->Blit | mtl4 | yes | 668.0 | 0.934 | 5 % | 120.7 | 0.195 |
| 1 encoder + M4DX transfer_continue (enc D\|B->D\|B + queue All->All) | mtl4 | yes | 663.2 | 0.927 | 9 % | 120.7 | 0.196 |
| encoder per copy + queue barrier Blit->Blit | mtl4 | yes | 825.9 | 1.155 | 8 % | 252.2 | 0.408 |
| 1 encoder, no barrier [floor] | mtl4 | yes | 558.9 | 0.781 | 7 % | 83.1 | 0.135 |

#### ov  (M2 Pro M=18, M5 Max M=37)

| arm | API | correct | M2 Pro µs | M2 Pro Mcyc | M2 Pro spread | M5 Max µs | M5 Max Mcyc |
|---|---|---|---|---|---|---|---|
| tracked, 1 serial encoder | classic | yes | 7019.5 | 9.813 | 2 % | 3424.9 | 5.548 |
| untracked, 1 serial encoder | classic | yes | 7019.6 | 9.813 | 2 % | 3425.4 | 5.549 |
| untracked, 1 concurrent encoder | classic | yes | 243.2 | 0.340 | 14 % | 53.9 | 0.087 |
| untracked, encoder per dispatch | classic | yes | 7021.4 | 9.816 | 4 % | 3425.2 | 5.549 |
| tracked, encoder per dispatch | classic | yes | 7021.4 | 9.816 | 2 % | 3424.6 | 5.548 |
| 1 encoder, no barrier | mtl4 | yes | 249.6 | 0.349 | 26 % | 53.9 | 0.087 |
| encoder per dispatch, no barrier | mtl4 | yes | 2350.6 | 3.286 | 3 % | 1149.2 | 1.862 |
| 1 encoder + encoder barriers (serial ref) | mtl4 | yes | 7022.3 | 9.817 | 2 % | 3424.2 | 5.547 |
| encoder per dispatch + queue barrier (serial ref) | mtl4 | yes | 7125.1 | 9.961 | 2 % | 3524.0 | 5.709 |

#### ovrc  (M2 Pro M=8, M5 Max M=19)

| arm | API | correct | M2 Pro µs | M2 Pro Mcyc | M2 Pro spread | M5 Max µs | M5 Max Mcyc |
|---|---|---|---|---|---|---|---|
| tracked | classic | yes | 953.7 | 1.333 | 2 % | 428.8 | 0.695 |
| untracked, no sync | classic | yes | 410.9 | 0.574 | 0 % | 158.4 | 0.257 |
| untracked + MTLFence chain (serial ref) | classic | yes | 988.6 | 1.382 | 1 % | 465.9 | 0.755 |
| no sync | mtl4 | yes | 411.0 | 0.575 | 0 % | 158.3 | 0.256 |
| queue barriers both ways (serial ref) | mtl4 | yes | 988.4 | 1.382 | 1 % | 466.2 | 0.755 |

#### ev  (M2 Pro M=192, M5 Max M=192)

| arm | API | correct | M2 Pro µs | M2 Pro Mcyc | M2 Pro spread | M5 Max µs | M5 Max Mcyc |
|---|---|---|---|---|---|---|---|
| C 1 queue, tracked buffers (automatic) | classic | yes | 22.0 | 0.031 | 57 % | 13.7 | 0.022 |
| C 1 queue, MTLEvent signal+wait | classic | yes | 23.8 | 0.033 | 58 % | 13.8 | 0.022 |
| C 2 queues, MTLEvent | classic | yes | 24.1 | 0.034 | 86 % | 13.3 | 0.021 |
| C 2 queues, MTLSharedEvent | classic | yes | 128.7 | 0.180 | 51 % | 133.3 | 0.216 |
| C 1 queue, untracked, no sync [floor] | classic | no (floor) | 22.8 | 0.032 | 75 % | 12.5 | 0.020 |
| M 1 queue, queue barrier | mtl4 | yes | 22.4 | 0.031 | 59 % | 12.9 | 0.021 |
| M 1 queue, MTLEvent signal+wait | mtl4 | yes | 25.3 | 0.035 | 50 % | 13.4 | 0.022 |
| M 2 queues, MTLEvent | mtl4 | yes | 24.4 | 0.034 | 52 % | 13.8 | 0.022 |
| M 2 queues, MTLSharedEvent | mtl4 | yes | 89.6 | 0.125 | 46 % | 35.1 | 0.057 |
| M 1 queue, no sync [floor] | mtl4 | no (floor) | 24.2 | 0.034 | 47 % | 13.6 | 0.022 |
| mixed C<->M queues, MTLSharedEvent | mixed | yes | 87.4 | 0.122 | 45 % | 84.6 | 0.137 |
| mixed C<->M queues, MTLEvent | mixed | yes | 24.7 | 0.035 | 46 % | 14.9 | 0.024 |
