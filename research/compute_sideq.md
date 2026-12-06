<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# The direct queue's dispatches on a second internal MTL4 queue (M4DX_COMPUTE_SIDEQ), 2026-12-06

Question (outside review, approved path): compute on separate MTL4 queues already overlaps render about as well as
D3DMetal's (M2 Pro 0.63 vs 0.71 ms/frame), but compute in the same command buffer as render overlaps ~0 against
D3DMetal's 1.49 ms. Metal 4 queue barriers are queue-wide, so one dependent dispatch holds back everything that
waits for Dispatch behind it. Would routing the direct queue's dispatches to an internal side queue, synchronised
by shared events, recover that overlap?

**Answer on the M5 Max: no, not with the dependency knowledge main has.** The conservative routing turns every
HZD direct-queue dispatch run into a render -> compute -> render round trip through two events (the P=0/Q=1 case of
the microbenchmark, the one that loses), and GPU busy goes up 7 %, span 16 %. The side queue only pays off when the
producer of a dispatch's input is at least one pass earlier *and* its consumer at least one pass later (P>=1, Q>=1),
and when the work items are larger than the ~25-35 us an event wait costs. Knowing P and Q needs per-resource
producer/consumer tracking (#220 M4DX_ENC_FENCE, #221 M4DX_RENDER_DEPS), which isn't merged.

All numbers: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**. Branch from main 3dbc920. Replays: capture hzd4,
`m4dx-replay ... --uav-barriers`, no vkd3d run active during any timing run.

## 1. Microbenchmark (bench/sideq.m, bench/results/m5max-2026-12-06-sideq.txt)

G = 16 groups; group g is a render pass R_g and a low-occupancy compute encoder C_g (32 threadgroups x 64).
C_g reads what R_{g-P} wrote (P = producer lag; "ind": no render producer), R_g reads what C_{g-Q} wrote (Q =
consumer lag; "none": only the frame end). One queue = what M4DX does today (C_g with a producer starts with a
queue barrier Fragment -> Dispatch, R_g with a consumer with Dispatch -> Vertex|Fragment). Two queues = render on
the main queue with one commit and a `signalEvent` per pass, compute on a side queue with one commit per encoder,
`waitForEvent` on the producer's value before it and on the consumer's before R_g. Median wall GPU ms of 21 reps,
quiet machine (round 2 of the results file):

| case | C 0.95 / R 1.19 ms (C_g ~60 us) | C 0.60 / R 0.61 ms (~37 us, HZD-sized) | C 0.25 / R 0.31 ms (~16 us) |
|---|---|---|---|
| 1q independent, no consumer | 1.371 | 0.747 | 0.375 |
| 2q independent, no consumer | 1.560 (+14 %) | 0.956 (+28 %) | 0.651 (+74 %) |
| 2q, all compute in one side CB | 1.394 (+2 %) | 0.728 (−3 %) | 0.515 (+37 %) |
| 1q P=0 / Q=1 (HZD's pattern under M4DX's rules) | 3.002 | 1.786 | 0.863 |
| 2q P=0 / Q=1 | 3.759 (+25 %) | 2.573 (+44 %) | 1.654 (+92 %) |
| 1q P=1 / Q=1 | 2.980 | 1.788 | 0.849 |
| 2q P=1 / Q=1 | **2.177 (−27 %)** | **1.508 (−16 %)** | 1.103 (+30 %) |
| 1q P=1 / Q=2 | 2.901 | 1.732 | 0.831 |
| 2q P=1 / Q=2 | **1.652 (−43 %)** | **1.194 (−31 %)** | 0.965 (+16 %) |
| 2q P=2 / Q=2 | 1.541 | 1.079 | 0.899 |
| event wait that blocks (ping-pong chain, per wait) | 25.7 us | 25.1 us | 32.7 us |

- On one queue, P makes no difference (the queue barrier waits for every earlier fragment stage anyway) and a
  consumer dependency (Q=1) doubles the time: the queue serialises R -> C -> R.
- A second queue wins big when both lags are >= 1 and each compute encoder is >= ~35 us: then compute runs next to
  the passes in between. It loses whenever a wait is on the work right before (P=0), because the event round trip
  (~25-33 us, research/xqueue_kick.md's 34 us) adds to the same serial chain.
- Commits themselves cost on the side queue: interleaving one commit per pass on two queues is 14-74 % slower than
  one queue even with no events at all, while one commit per pass on one queue costs nothing (1qc rows). One side
  command buffer for all compute is as fast as one queue.

## 2. Prototype (`M4DX_COMPUTE_SIDEQ=1`, branch compute-sideq-proto, not proposed for merge)

Queue mode, lists encoded at submit. `src/unix/src/sideq.rs` translates every queue barrier M4DX would emit on one
queue into events:
- a dispatch whose pending compute barrier waits for any non-Dispatch stage, or that follows a main encoder whose
  producer barrier includes Dispatch (or a main compute encoder, a full barrier, a timestamp, the start of the call),
  waits for all main work so far: the main command buffer is committed there and the side queue waits for that
  timeline value (no commit, and no new wait, when nothing was encoded on main since);
- a main encoder whose queue barrier waits for Dispatch, or whose stages a side producer barrier covers, makes the
  main queue wait for the side timeline before its next commit;
- the end of the call commits an empty main command buffer behind a wait for the side work (a queue `signalEvent`
  does **not** wait for an earlier `waitForEvent` that no commit follows: sideqtest S1 failed under GPU load without
  it), ID3D12CommandQueue::Wait also waits on the side queue, upload memory isn't reused before the side work that
  reads it completed, and queues with no render work (D3D12 compute queues) don't route.
- `M4DX_COMPUTE_SIDEQ=2`: only dispatches that need no wait for main work move ("no render producer in flight").

hzd4, per frame on the direct queue: 24 compute encoders (as on main), **24 side waits on main, 24 main waits on
the side**: every dispatch run has a render producer right before it and a render consumer right after it, as far
as the barrier stages tell. With =2, 1 compute encoder per frame qualifies.

GPU time, ABBA 8 rounds, `--no-images --uav-barriers`, median of per-run medians over frames 5-59:

| config | GPU busy ms | GPU span ms | CPU ms | commits/frame |
|---|---|---|---|---|
| flag off (= main) | 5.232 [5.191-5.246] | 8.661 | 8.833 | 24 |
| =1 | 5.589 [5.564-6.018] (+6.8 %) | 10.047 (+16 %) | 10.228 | 70 |
| =2 | 5.245 [5.225-5.258] (+0.2 %) | 8.741 | 8.901 | 25 |

An earlier =1 build that also routed the compute queue and ended side encoders more often: +11 % busy, +20 % span.

Metal System Trace (deferred, back to back, 59-frame window; perf states differ, =1 ran mostly at Minimum, so
compare the structure, not the ms):

| per frame | flag off | =1 |
|---|---|---|
| compute alongside V/F, ms | 0.121 | **0.003** |
| ... same command buffer | 0.111 | 0.003 |
| compute-channel time in compute-only command buffers, ms | 0.889 | 2.131 |
| commits | 25.4 | 66.9 |
| Metal 4 "n/a" work (event waits), ms | 0.03 | 4.41 |

Images (one image run each, compare.py vs flag off): worst frame 0.0025 % (=1), within the replay's own noise.

Tests: tests/sync/sideq.cpp (`sideqtest`: queue Signal after a dispatch, queue Wait across two direct queues, copy ->
dispatch after heavy render work, dispatch -> copy) passes with the flag on and off; tools/run-tests.sh with the
flag on passed every test in a quiet run except timestamptest before timestamps became ordering points (fixed).
Under heavy GPU load from other agents, flag-on runs showed copysynctest/readbacktest failures that came with GPU
timeouts (MTL4CommandQueueError 1) and didn't reproduce in 6 quiet repeats; not chased further since the path
doesn't win. No vkd3d run (nothing proposed for merge).

## 3. What would make it win

1. **Producer lag (P>=1)**: a side dispatch must wait only for the main commit that contains its real producer, and
   that commit must exist: main would commit after every render encoder that a later dispatch may read (one commit
   per pass costs nothing on one queue, 1qc rows), and the dispatch waits for the commit of its producer pass
   (#220's `writers`/`trans` tables give that pass). research/enc_fence.md found most HZD producers queued right
   before the dispatch, so P=0 may stay common.
2. **Consumer lag (Q>=1)**: render work waits for the side queue only where it reads what a dispatch wrote (#221's
   obligations: 2 of 143 render encoders per frame wait for Dispatch first thing, 17 at all). Without it every pass
   after a dispatch run waits for it.
3. **Work size**: HZD's direct-queue compute encoders average ~37 us on the M5 Max replay, the size where the
   side queue just breaks even with P=1/Q=1 and wins with Q=2. The GPU-bound M2 Pro runs them 2-3x longer, which is
   the regime where the microbenchmark gains 27-43 %; the event cost (~30 us) is a property of the firmware and
   probably similar.
4. Batch side commits: one side command buffer per run of independent dispatches costs nothing (2q1 rows); one per
   dispatch costs.

So the side queue is the second half of #220/#221, not a replacement: with both merged, rerun the prototype with
waits taken from their producer/obligation data and measure on the M2 Pro.

## Reproducing

```
clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/sideq.m -o sideq && ./sideq 16 5000 32 50 1024
git checkout compute-sideq-proto && tools/build.sh
M4DX_COMPUTE_SIDEQ=1 M4DX_PASSLOG=pl.log m4dx-replay hzd4 out --no-images --uav-barriers   # Xs c/m/w lines: side
                                                       # commits, main waits on side, side waits on main
tools/trace/metal_trace.py concurrency <trace> --process replay --frames 60
```
