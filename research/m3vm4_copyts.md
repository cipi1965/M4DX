<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Classic Metal vs Metal 4 on Apple8: copies, timestamps, submission (2026-12-07)

Question: on the M2 Pro (Apple8), do copies, GPU timestamps or command-buffer submission cost more GPU time, or leave
the GPU idle for longer, through the Metal 4 API than through classic Metal? Both Metal 4 stacks (M4DX and D3DMetal
4.0b3) use ~22 % more Mcycles per HZD frame than D3DMetal 3.0, which uses classic Metal.

Machines:
- **M2 Pro 16-core GPU (Apple8), 32 GB, macOS 27.0.1.**
- **M5 Max 40-core GPU, macOS 27.2.1** (control).

Bench: `bench/copytsbench.m`; the build line is at its top. Raw CSVs:
- `bench/results/m3vm4-copyts-{m2pro,m5max}-full.csv`: copies, ts, xq.
- `-sub.csv`: submission, with the 13 arms.
- `-ts.csv`: timestamps, with the own-encoder arm.

## Summary

| what (per unit, hot, medians) | M2 Pro classic | M2 Pro MTL4 | M5 Max classic | M5 Max MTL4 |
|---|---|---|---|---|
| copies / fills / uploads, same ops in one encoder | = | **= or 6–10 % cheaper** | = | = |
| Blit→Blit barrier between two copies (MTL4 only) | — | **1.5–1.6 µs** | — | 0.8–1.2 µs |
| timestamp write at an encoder boundary | **~0** (stage-boundary sample) | ~0.05 µs (in-encoder `writeTimestamp`) | ~0 | ~0 |
| timestamp write between encoders | — | **14.2 µs** (`writeTimestampIntoHeap`, M4DX's EndQuery) | — | 0.07–0.39 µs |
| GPU resolve, one call per CB | 20–24 µs (`resolveCounters`), **but values stale** | **110–132 µs** (`resolveCounterHeap`) | 1.7–3 µs | 23–38 µs |
| CB boundary, no events (22 commits or `commit:count:22`) | 0.4–0.6 µs idle | 0.3–0.6 µs idle | 0.4 µs | 0.4 µs |
| MTLSharedEvent signal per CB | 10–23 µs idle | 10–23 µs idle | ~0 | ~0 |
| MTLSharedEvent wait on a value signalled just before | **~120 µs** idle | 29–31 µs idle | 127–133 µs | 19–21 µs |
| MTLEvent (non-shared) wait + signal per CB | ~0 | ~0 | ~0 | ~0 |

- **Copies:** classic Metal has no GPU-time advantage, on either GPU.
  - MTL4 compute-encoder copies and fills cost the same as classic blits. Many small copies are 6–10 % cheaper in MTL4.
  - What costs in MTL4 is a barrier between copies: ~1.6 µs each on the M2 Pro.
- **Timestamps:** this is the big Apple8-only cost, and it is in M4DX's own path, not in Metal 4 as such.
  - A command-buffer-level `writeTimestampIntoHeap` costs **14 µs of GPU time per stamp on the M2 Pro**. On the
    M5 Max it costs 0.07–0.39 µs. 600 stamps add 8.5 ms (11.9 Mcycles) to a 3.9 ms frame.
  - Each `resolveCounterHeap` call costs 110–132 µs.
  - The same 600 stamps written inside encoders (`writeTimestampWithGranularity`) cost ~0. Classic stage-boundary
    samples also cost ~0.
- **Submission:** classic Metal has no advantage.
  - Splitting a frame into 22 command buffers costs the same on both APIs: ~0.5 µs per boundary, with no clock
    drop.
  - `MTLSharedEvent` waits are cheaper on MTL4 than on classic (30 vs 120 µs per CB).
  - On the M2 Pro, every shared-event *signal* idles the GPU for 10–23 µs on both APIs. On the M5 Max it doesn't.
    M4DX signals a timeline shared event after every commit.

## Method

- One classic `MTLCommandQueue` and one `MTL4CommandQueue` on the same device, doing the same work.
- GPU time:
  - classic: `MTLCommandBuffer` `GPUStartTime`/`GPUEndTime`;
  - MTL4: `MTL4CommitFeedback` `GPUStartTime`/`GPUEndTime`.
- The GPU clock comes from IOReport (`bench/gpufreq.h`), sampled around every arm sample. Mcycles = ms × MHz / 1000.
- Arms are interleaved: forward order on even rounds, reversed on odd rounds (ABBA). Each run has 10 rounds plus 1
  warm round.
- Rounds where the arms' clocks differ by more than 10 % are dropped. If fewer than 3 rounds are left, all rounds
  are used, flagged "(all; clocks differed)".
  - Every M2 Pro round was kept: 1396–1398 MHz, which is its top clock.
  - On the M5 Max, the big-pass submission test (saturating ALU) ran at 1260–1400 MHz, so its rounds were all used.
    Compare that test in Mcycles.
- Every arm is checked once per round:
  - copies: the target is poisoned, then compared byte for byte with a CPU model of the copies;
  - ts / sub: the passes form a serial integer hash chain over one buffer, so a missing dependency changes the
    result. It must match the other arms bit for bit. The timestamps must be non-zero, not
    `MTLCounterErrorValue`, and in order. A GPU resolve must match the CPU resolve of the same heap;
  - xq: the data must arrive through the 3-queue chain.

  All arms passed except the ones marked FAIL below.
- **Copies:** each sample is one CB, run right after a ~2 ms ALU heater on the same queue. An `MTLSharedEvent`
  gates the heater so it never overlaps the sample, as `encbench --heat` does. 15 samples per arm sample, median.
  The arms are:
  - classic blit encoder, with hazard-tracked or untracked resources;
  - MTL4 compute encoder copy ops, with no barriers, or a `barrierAfterEncoderStages:Blit beforeEncoderStages:Blit`
    between ops.
- **ts:** 300 passes over 22 CBs, one compute encoder with one dispatch (~5 µs) per pass. Every pass waits for the
  previous one: classic uses an `MTLFence`, MTL4 a queue barrier at the start of each encoder, as M4DX does.
  - 600 timestamps: the start and end of every pass.
  - The classic frame is 22 commits; the MTL4 frame is one `commit:count:22`.
  - Frames run back to back, 2 in flight, 16 measured + 2 warm per arm sample.
  - Apple8 supports only stage-boundary sampling. The dispatch- and blit-boundary sampling points report
    unsupported, so `sampleCountersInBuffer` couldn't be tested.
- **sub:** 22 passes, each a serial dependency, as 1 CB or 22 CBs. Two sizes: ~200 µs and ~20 µs per pass. Frames
  run back to back, 2 in flight, 20 measured + 3 warm.
  - "gap" = the next CB's (or commit's) GPU start minus the previous one's GPU end.
- **xq:** a 3-step copy chain over two queues, each step waiting on the previous one through an event. Hop =
  step start − previous step end.

## 1. Copies (GPU µs per CB, median; Mcycles; ratio vs classic tracked)

| test | arm | M2 Pro µs | Mcycles | ratio | M5 Max µs | Mcycles | ratio |
|---|---|---|---|---|---|---|---|
| b2b 512 × 256 B, private | classic blit tracked | 79.7 | 0.111 | 1.000 | 65.7 | 0.107 | 1.000 |
| | classic blit untracked | 78.9 | 0.110 | 0.991 | 66.1 | 0.107 | 1.001 |
| | **MTL4 compute copy** | **71.0** | 0.099 | **0.899** | 61.0 | 0.099 | 0.926 |
| | MTL4 + barrier between copies | 873.0 | 1.221 | 10.9 | 658.0 | 1.066 | 10.1 |
| b2b 4 × 16 MB, private | classic tracked / untracked | 696.9 / 697.1 | 0.973 | 1.000 / 1.003 | 241.4 / 241.6 | 0.391 | 1.000 / 0.998 |
| | MTL4 / + barriers | 700.6 / 709.5 | 0.979 / 0.989 | 1.004 / 1.014 | 242.2 / 245.7 | 0.392 / 0.398 | 1.004 / 1.017 |
| b2b 4 × 16 MB, shared→private (upload) | classic tracked / untracked | 691.5 / 693.7 | 0.967 / 0.970 | 1.000 / 1.001 | 243.0 / 244.7 | 0.394 / 0.396 | 1.000 / 1.004 |
| | MTL4 / + barriers | 687.7 / 707.5 | 0.961 / 0.985 | 0.998 / 1.024 | 244.0 / 246.3 | 0.395 / 0.398 | 0.996 / 1.003 |
| b2t 64 tiles 128² RGBA8 | classic tracked / untracked | 149.6 / 152.9 | 0.209 / 0.214 | 1.000 / 1.023 | 133.8 / 133.6 | 0.217 | 1.000 / 1.001 |
| | MTL4 / + barriers | 150.4 / 150.4 | 0.210 | 1.006 / 1.008 | 133.8 / 134.2 | 0.217 | 1.004 / 1.002 |
| b2t 4096² RGBA8 (64 MB) | classic tracked / untracked | 745.8 / 743.0 | 1.043 / 1.039 | 1.000 / 0.993 | 246.8 / 247.0 | 0.400 | 1.000 / 1.001 |
| | MTL4 / + barriers | 738.7 / 739.7 | 1.033 / 1.028 | 0.990 / 0.987 | 248.2 / 247.2 | 0.402 / 0.400 | 1.007 / 1.002 |
| t2t 2048² RGBA16F, whole texture | classic tracked / untracked | 337.3 / 337.0 | 0.472 / 0.471 | 1.000 / 0.998 | 116.0 / 115.9 | 0.188 | 1.000 / 1.000 |
| | MTL4 / + barriers | 336.3 / 336.2 | 0.470 | 0.998 / 0.999 | 115.7 / 115.0 | 0.187 / 0.186 | 0.996 / 0.993 |
| t2t 64 regions 128² RGBA8 | classic tracked / untracked | 155.8 / 155.0 | 0.218 / 0.217 | 1.000 / 0.996 | 144.8 / 144.6 | 0.235 / 0.234 | 1.000 / 0.998 |
| | MTL4 / + barriers | 152.8 / 153.5 | 0.214 | 0.982 / 0.985 | 145.8 / 146.2 | 0.236 / 0.237 | 1.009 / 1.008 |
| fill 256 × 4 KB | classic tracked / untracked | 39.6 / 39.8 | 0.055 / 0.056 | 1.000 / 0.999 | 33.0 / 32.9 | 0.053 | 1.000 / 0.999 |
| | **MTL4** / + barriers | **36.9** / 417.0 | 0.052 / 0.582 | **0.940** / 10.5 | 33.1 / 238.8 | 0.054 / 0.387 | 1.004 / 7.22 |
| fill 64 MB | classic tracked / untracked | 339.8 / 345.9 | 0.474 / 0.484 | 1.000 / 0.992 | 92.4 / 91.8 | 0.150 / 0.149 | 1.000 / 1.001 |
| | MTL4 / + barriers | 343.8 / 333.9 | 0.481 / 0.465 | 1.023 / 0.973 | 92.1 / 92.8 | 0.149 / 0.150 | 1.000 / 1.004 |
| b2t 16 × 1024² RGBA8, 2 encoders | classic tracked / untracked | 776.8 / 768.3 | 1.086 / 1.074 | 1.000 / 0.997 | 244.0 / 244.8 | 0.395 / 0.397 | 1.000 / 0.999 |
| | MTL4 / + barriers | 768.6 / 806.6 | 1.075 / 1.128 | 0.990 / 1.031 | 246.0 / 265.0 | 0.399 / 0.429 | 1.006 / 1.085 |
| same + 16 × `optimizeContentsForGPUAccess` | classic tracked / untracked | 766.9 / 767.2 | 1.071 / 1.073 | 1.000 / 1.005 | 243.9 / 245.5 | 0.395 / 0.398 | 1.000 / 1.006 |
| | MTL4 / + barriers | 762.9 / 798.3 | 1.067 / 1.115 | 1.003 / 1.047 | 245.0 / 266.2 | 0.397 / 0.430 | 1.004 / 1.087 |

Clocks: M2 Pro 1390–1398 MHz in every row; M5 Max 1616–1620 MHz.

- On both GPUs, MTL4 copy ops in a compute encoder cost **the same as classic blits** for large copies, uploads,
  texture copies and fills (±2.5 %).
- They cost **6–10 % less** for many small copies or fills. Hazard tracking makes no difference to classic blits:
  tracked and untracked are equal.
- A barrier between copies costs:
  - M2 Pro: (873 − 71) / 511 = **1.57 µs** per Blit→Blit barrier between small copies, 1.49 µs between fills;
  - M5 Max: 1.17 / 0.81 µs.

  Between large copies the barrier hides behind the copy. A classic blit encoder pays nothing like it: it ran
  512 copies into one buffer, tracked or not, at the barrier-free MTL4 cost. M4DX should keep emitting copy
  barriers only for real overlaps (D3D12 barriers or overlapping ranges), never per copy.
- `optimizeContentsForGPUAccess` after a blit upload costs nothing measurable through either API: the
  "+ optimize" rows are equal to or below the upload-only rows. The upload apparently leaves the texture already
  GPU-optimised.

## 2. Timestamps (300 passes, 22 CBs, 600 stamps)

Frame GPU µs, median of 10 rounds. Both machines are from the `-ts` run (with the own-encoder arm); the full runs
agree within 10 % on the M2 Pro and give lower stamp and resolve costs on the M5 Max (below). "pass µs" is the
median end − start stamp of a pass, i.e. what one stamp pair brackets.

| arm | M2 Pro frame µs | Mcycles | ratio vs classic none | M5 Max frame µs | Mcycles | ratio | pass µs (M2 / M5) | check |
|---|---|---|---|---|---|---|---|---|
| classic, no stamps | 3961 | 5.54 | 1.000 | 4429 | 7.17 | 1.000 | — | ok |
| classic stage-boundary samples, CPU `resolveCounterRange` | 3946 | 5.52 | 1.000 | 4441 | 7.19 | 1.001 | 5.0 / 14.1 | ok |
| classic + 1 GPU `resolveCounters` (extra CB) | 3966 | 5.54 | 1.004 | 4470 | 7.24 | 1.010 | | **FAIL** (stale) |
| classic + GPU `resolveCounters` per CB (in the next CB) | 4380 | 6.12 | 1.113 | 4503 | 7.30 | 1.011 | | **FAIL** (stale) |
| MTL4, no stamps | 3893 | 5.43 | 0.990 | 4393 | 7.12 | 0.990 | — | ok |
| MTL4 `writeTimestampWithGranularity:Precise` inside the pass encoder | 3921 | 5.47 | 0.981 | 4441 | 7.19 | 1.000 | 4.9 / 13.9 | ok |
| MTL4 `…Relaxed` inside the pass encoder | 3858 | 5.39 | 0.983 | 4380 | 7.10 | 0.992 | 4.9 / 14.0 | ok |
| MTL4 own encoder per stamp (queue barrier + Precise stamp) | 10654 | 14.88 | 2.685 | 4400 | 7.13 | 0.993 | 7.3 / – | **FAIL** (M2 Pro: order; M5 Max: all 600 stamps 0) |
| **MTL4 CB-level `writeTimestampIntoHeap` (M4DX's EndQuery), CPU resolve** | **12387** | **17.31** | **3.100** | 4628 | 7.50 | 1.046 | 7.2 / 12.1 | ok |
| + 1 GPU `resolveCounterHeap` of all 600 (last CB) | 12401 | 17.33 | 3.122 | 4599 | 7.45 | 1.039 | | ok |
| + `resolveCounterHeap` per CB | 14820 | 20.71 | 3.758 | 5471 | 8.86 | 1.234 | | ok |
| + per CB + scratch copy (M4DX #224 default) | 15066 | 21.05 | 3.848 | 5539 | 8.97 | 1.253 | | ok |

Clocks: M2 Pro 1396–1398 MHz in every round; M5 Max 1620 MHz.

Per unit, M2 Pro:
- **CB-level stamp:** (12387 − 3893) / 600 = **14.2 µs** (the full run gives 15.7 µs).
- **`resolveCounterHeap`:** (14820 − 12387) / 22 = **111 µs per call**; the full run gives 132 µs. One call
  covering all 600 slots costs +15 to +270 µs (the two runs differ).
- **In-encoder stamp:** ≤ 0.05 µs.
- **Classic stage-boundary sample:** ~0.
- **Classic `resolveCounters`:** 20–24 µs per call.

Per unit, M5 Max (`-ts` run / full run):
- CB-level stamp: 0.39 / 0.07 µs;
- `resolveCounterHeap`: 38 / 23 µs per call;
- classic `resolveCounters`: 3 / 1.7 µs per call.

What this means:
- **The Apple8 MTL4 timestamp cost is the command-buffer-level `writeTimestampIntoHeap`, not the counter heap.**
  - The same 600 stamps written *inside* the encoders that hold the work cost nothing measurable, on both GPUs.
  - 14 µs is about what the M2 Pro charges for an extra encoder boundary with a drain: the "own encoder" arm costs
    11.3 µs per stamp, and cost_model.md puts a compute encoder at 8–14 µs. A CB-level stamp probably becomes one
    on Apple8.
  - On the M5 Max both are ~free, which matches "no gap on the M5 Max".
- **The resolve is the second cost.** On the M2 Pro each `resolveCounterHeap` costs ~110–130 µs, against ~23 µs
  on the M5 Max. Classic `resolveCounters` costs 20–24 µs on the M2 Pro.
  - HZD's M4DX path has ~9 resolves per frame (ts_cpu.md): ~1–1.2 ms on the M2 Pro.
  - That lines up with the ~2 ms/frame resolve cost seen on the M4.
  - `M4DX_TS_MODE=cpu` (CPU `resolveCounterRange`, 1.4–4 µs of CPU for 600 values) already removes it.
- **At the same count, classic costs ~0 GPU time.** D3DMetal 3.0's path is not observable here. But the only
  classic timestamp Apple8 supports is the stage-boundary sample, and those cost nothing:
  - they are free with a CPU resolve;
  - they are +0.4 ms with a classic GPU resolve per CB.

  M4DX's default (CB stamps + a GPU resolve per CB + copy) costs **11.2 ms** for the same 600 stamps on the M2
  Pro, and 0.6–1.1 ms on the M5 Max.
- **Correctness findings:**
  - *Classic GPU `resolveCounters` of stage-boundary samples returns stale values* (samples from an earlier frame)
    for some of the frame's samples. This happens on both GPUs: 1–22 per check, in every round. It happens when the
    resolve is in the same CB behind a fence, in the next CB, or in the next CB behind an `MTLEvent` wait/signal.
    Only the CPU resolve after completion is always right.
    - This suggests the samples are written at command-buffer completion, which would also explain why they are
      free.
  - *An MTL4 Precise stamp in an encoder of its own (queue barrier + stamp, no dispatch) is unreliable.*
    - On the M2 Pro the queue barrier does not order it: the stamps of two consecutive "stamp encoders" came out in
      reverse order (195 of 600).
    - On the M5 Max none of the 600 stamps was written (all 0). The encoder seems to be dropped as empty, which is
      also why that arm costs nothing there. Inside an encoder that also holds
    the dispatch, the order and the bracketed pass time match the classic end-of-encoder samples (4.9 vs 5.0 µs).
- **Could M4DX use it?**
  - Classic sample buffers can't be attached to MTL4 encoders. `MTL4RenderPassDescriptor` and the MTL4 compute
    encoder have no `sampleBufferAttachments`, and MTL4 only takes an `MTL4CounterHeap`. So D3DMetal 3.0's free
    path is not available as such.
  - The MTL4 equivalent is: **write EndQuery(TIMESTAMP) as `writeTimestampWithGranularity` inside the encoder
    holding the preceding work**. That is the open compute encoder, or, for render, `afterStage:` (not measured
    here). If no encoder is open, use the start of the next encoder that contains work, after its barrier. Combine
    it with `M4DX_TS_MODE=cpu`.
  - That brings the per-stamp cost from 14 µs to ~0 and the per-resolve cost from ~120 µs to 0 on Apple8.
  - D3D12 semantics: an end-of-encoder Precise stamp after the encoder's last dispatch brackets the work as the
    classic end-of-encoder sample does (pass µs 4.9 vs 5.0). This was not verified under concurrent dispatches.
  - Don't put the stamp in an encoder of its own: that costs as much as the CB-level stamp and is not ordered.

## 3. Submission (22 serialized passes per frame)

Frame GPU µs (first CB start → last CB end), median over 10 rounds, recomputed from the raw rows (see "Bench
notes"). gap = GPU idle between consecutive CBs or commits: the sum over the frame, and the median per boundary.
Big passes are ~200 µs each, small ones ~20 µs.

| arm | M2 Pro big µs | Mcycles | gaps Σ / med µs | M2 Pro small µs | Mcycles | gaps Σ / med µs | M5 Max big Mcycles | M5 Max small µs | gaps Σ / med µs |
|---|---|---|---|---|---|---|---|---|---|
| classic 1 CB | 4456 | 6.23 | — | 442.2 | 0.618 | — | 7.17 | 363.7 | — |
| classic 22 CBs, 22 commits | 4461 | 6.24 | 11 / 0.51 | 455.1 | 0.636 | 9 / 0.38 | 7.07 | 367.1 | 8 / 0.38 |
| classic 22 + **MTLSharedEvent** wait+signal per CB | 7240 | 10.12 | **2816 / 122** | 2854 | 3.990 | 2400 / 109 | 10.68 | 3236 | 2860 / 133 |
| classic 22 + MTLSharedEvent signal only | 4660 | 6.50 | 207 / 0.62 | 934.0 | 1.306 | 483 / 10.8 | 7.07 | 367.1 | 8 / 0.38 |
| classic 22 + MTLSharedEvent wait, value already reached | 4461 | 6.24 | 12 / 0.50 | 456.0 | 0.638 | 9 / 0.38 | 7.07 | 367.1 | 8 / 0.38 |
| classic 22 + MTLEvent wait+signal per CB | 4462 | 6.24 | 11 / 0.50 | 454.7 | 0.636 | 8 / 0.38 | 7.13 | 367.5 | 8 / 0.38 |
| MTL4 1 CB | 4457 | 6.22 | — | 439.9 | 0.615 | — | 7.07 | 360.8 | — |
| MTL4 22 CBs, 1 `commit:count:22` | 4452 | 6.22 | (one feedback) | 449.8 | 0.629 | — | 7.08 | 363.6 | — |
| MTL4 22 CBs, 22 commits | 4452 | 6.22 | 12 / 0.56 | 449.8 | 0.629 | 7 / 0.33 | 7.08 | 363.5 | 8 / 0.38 |
| MTL4 22 + queue **MTLSharedEvent** wait+signal per commit | 5205 | 7.27 | **798 / 31** | 1658 | 2.318 | 1217 / 29 | 7.67 | 774.4 | 416 / 19 |
| MTL4 22 + MTLSharedEvent signal only | 4648 | 6.49 | 213 / 0.62 | 923.7 | 1.291 | 481 / 9.8 | 7.08 | 363.8 | 8 / 0.38 |
| MTL4 22 + MTLSharedEvent wait, value already reached | 4453 | 6.22 | 12 / 0.58 | 448.5 | 0.627 | 7 / 0.35 | 7.08 | 363.7 | 8 / 0.38 |
| MTL4 22 + MTLEvent wait+signal per commit | 4454 | 6.22 | 12 / 0.56 | 447.7 | 0.626 | 7 / 0.33 | 7.06 | 363.7 | 8 / 0.38 |

Clocks: M2 Pro 1396–1398 MHz in every round, including the arms with large gaps: back-to-back frames with up to
2.8 ms of idle per frame did not lower its clock here. M5 Max small: 1603–1618 MHz; big: 1262–1399 MHz (power
limited), so compare big in Mcycles.

- **Command buffer count and commit style cost the same on both APIs.**
  - 22 CBs instead of 1 cost +5 µs (big) / +10–13 µs (small) per frame on the M2 Pro: ~0.5 µs of idle per boundary.
  - Per-CB GPU start latency (median gap) is 0.33–0.56 µs for classic N×commit, MTL4 N×commit and MTL4
    `commit:count:` alike.
  - The MTL4 frames are 0.1–1 % *cheaper* than the classic ones.
- **An `MTLSharedEvent` wait on a value signalled just before idles the GPU:**
  - classic: 109–133 µs per CB, on both GPUs;
  - MTL4: 29–31 µs per CB (M2 Pro), 19–21 µs (M5 Max).

  MTL4 is the cheaper API here. A wait on a value already reached when encoded costs nothing on either.
- **On the M2 Pro only, an `MTLSharedEvent` signal costs 10–23 µs of idle each, on both APIs.**
  - 22 signals: +200 µs per frame with 200 µs passes, +480 µs with 20 µs passes.
  - On the M5 Max a signal is free.
  - M4DX signals its queue-timeline `MTLSharedEvent` after **every commit** (`queue.rs`, `commit`), plus the app's
    fence Signals. On Apple8 that is ~10–20 µs per commit, whichever API is used.
- **Non-shared `MTLEvent` wait+signal costs nothing on either API and either GPU.**

## 4. Mixing a classic queue and an MTL4 queue (xq)

A 3-step copy chain (1 MB per step) over two queues. Median of 15 hops × 10 rounds. The data arrived correctly in
every arm.

| chain | event | M2 Pro hop 1 / hop 2 µs | M5 Max hop 1 / hop 2 µs |
|---|---|---|---|
| classic → classic (2nd queue) → classic | MTLSharedEvent | 127 / 97 | 130 / 118 |
| MTL4 → MTL4 (2nd queue) → MTL4 | MTLSharedEvent | 57 / 43 | 30 / 29 |
| classic → MTL4 → classic | MTLSharedEvent | 46 / 73 | 28 / 128 |
| classic → classic → classic | MTLEvent | 0.4 / 26.5 | 0.8 / 0.4 |
| MTL4 → MTL4 → MTL4 | MTLEvent | 0.4 / 26.2 | 0.5 / 0.4 |
| classic → MTL4 → classic | MTLEvent | 0.5 / 22.2 | 0.8 / 0.4 |

- **A classic queue and an MTL4 queue can share a frame.** They synchronise through `MTLEvent` or
  `MTLSharedEvent`, in both directions.
- The hop costs the same as between two queues of one API. With an `MTLEvent` it is 0.4–0.8 µs, apart from an
  M2 Pro-only ~25 µs on the second hop, which appears for every API combination.
- A classic queue *waiting* on a shared event is the slow direction: ~70–130 µs.
- Other compatibility facts, from this bench:
  - every compute PSO is made with the classic `newComputePipelineStateWithFunction:` and used in both classic and
    MTL4 encoders;
  - buffers and textures, tracked or untracked, are used by both queues.

  Classic counter sample buffers can't be used by MTL4 (above).

## Conclusions

1. **Copies: no classic API is cheaper on Apple8.** MTL4 compute-encoder copies, uploads, texture copies, fills and
   `optimizeContentsForGPUAccess` cost the same as classic blits, or 6–10 % less for many small ops. The only MTL4
   copy cost to watch is per-copy barriers, ~1.6 µs each on the M2 Pro. Nothing to adopt.
2. **Timestamps: the large Apple8-only cost is the command-buffer-level timestamp.**
   - `writeTimestampIntoHeap` costs 14 µs per stamp on the M2 Pro, against 0.07–0.39 µs on the M5 Max.
   - `resolveCounterHeap` costs ~110–130 µs per call, against 23–38 µs on the M5 Max.
   - Classic stage-boundary sampling at the same count costs ~0, and its GPU resolve, which also returns stale
     values, costs 20–24 µs per call.

   M4DX can't attach classic sample buffers to MTL4 encoders. It can get the same ~0 cost with in-encoder
   `writeTimestampWithGranularity` plus `M4DX_TS_MODE=cpu`. Estimated saving on the M2 Pro:
   - at HZD's ~14 stamps and ~9 resolves per frame (ts_cpu.md): ~0.2 ms of stamps and ~1–1.2 ms of resolves;
   - at 600 stamps per frame: ~8.5 ms of stamps.

   That is the one item here that could explain part of the Apple8-only gap. Worth an HZD popcheck with
   `M4DX_TS_MODE=cpu`, then an in-encoder EndQuery prototype.
3. **Submission: no classic advantage.**
   - CB boundaries cost ~0.5 µs on both APIs, and `commit:count:` costs the same as N commits.
   - Shared-event waits are 4× cheaper on MTL4.
   - Apple8 charges 10–23 µs of GPU idle per `MTLSharedEvent` signal on both APIs. M4DX signals one per commit, so
     the lever is to signal less, not to change the API:
     - signal the timeline event only when a CPU waiter or allocator reuse needs it;
     - or use a non-shared `MTLEvent` for GPU-only ordering, which is free.
   - At 1398 MHz, back to back, these gaps did not lower the M2 Pro's clock. With CPU pacing they would also feed
     DVFS (gpu_perfstate.md).
4. **Mixing classic and MTL4 is possible:** PSOs and resources work across both, and the two queue types interoperate
   through events. But for copies, timestamps and submission there is nothing on the classic side worth moving to.

## Bench notes

- `bench/copytsbench.m` sections: `copies | ts | sub | xq | all`, with `--rounds`, `--reps` and `--heat`.
- The full run used an earlier build without the sub signal-only, wait-reached and own-encoder-stamp arms.
- The sub arms were rerun on their own.
- The ts section was rerun with the own-encoder arm: on the M2 Pro, and on the M5 Max.
- `MAXARMS` was 12 in the build that ran the 13-arm sub section. The 13th arm's summary line aliased the next
  round's arm 0. The raw rows are correct (each is printed before the overwrite), and the sub table above was
  recomputed from them with the same rules. The bench now has `MAXARMS` 16 and a guard.
- The M2 Pro runs held `~/Developer/M4DX/out/m3vm4/gpu.lock`; the M5 Max runs held the opt gpu.lock with no
  vkd3d or replay running.
