<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# The "unattributed kick" GPU idle: timestamp resolves, not cross-queue waits (2026-12-06)

Question: on the GPU-bound M2 Pro, s2's Metal System Trace of HZD (main 99d3237 + `M4DX_UAV_TRACK=1
M4DX_LIST_CARRY=1 M4DX_PRODUCER_NARROW=1`) shows **2.37 ms/frame** of GPU idle in `metal_trace.py gaps`' class
"queued: unattributed kick (event/commit?)", against 0.05 for D3DMetal. The guess was the shared-event waits and
signals between HZD's queues. This note checks that.

> Added to main on 2026-12-26 from #222 (branch `xqueue-kick`, 2026-12-06). The timestamp resolves it describes were fixed later
> (`research/ts_cpu.md`, #268, #269, #280). `tools/replay/queuewaits.py` and its extra pass log fields are only on that branch.

Machine for every number here: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**. Captures hzd3/hzd4, branch
`xqueue-kick` from main 99d3237.

**Result.** The kick idle comes from the **D3D12 timestamp queries** (`timestamps.rs`): each `EndQuery(TIMESTAMP)`
resolves its counter-heap slot with a command-buffer-level `resolveCounterHeap` in the middle of the command
buffer. Each one costs ~32 µs of GPU idle in a microbenchmark and 50–130 µs in the replay trace. HZD writes 14 per
frame. Cross-queue waits cost nothing here: HZD waits on values that are almost always already reached. Timestamps
are #152/#163's area, so this branch has only the bench, the census tool and this note. No sync change.

## 1. What a dependency costs in Metal 4 (bench/kickbench.m)

`bench/results/m5max-2026-12-06-kickbench.txt`. A producer command buffer fills the GPU for ~1.9 ms, and a small
consumer is committed long before the producer ends. Gap = consumer GPU start − producer GPU end (commit feedback).
Values are medians over 40 reps, and both configurations (64 and 512 consumer threadgroups) agree within 1 µs.

| dependency | gap (µs) |
|---|---|
| same queue, queue barrier (`barrierAfterQueueStages`, what the ECL barrier does) | 0.4 |
| same queue, + `signalEvent` on a timeline after each commit (what every M4DX commit does) | 0.4 |
| same queue, `MTLFence` update/wait | 0.4 |
| same queue, + `waitForEvent` on a value already reached | 0.5 |
| (a) **two queues, B `waitForEvent` on A's `signalEvent`** (signal still pending on the GPU) | **34** |
| two queues, B's wait committed before A's signal (a wait on a later signal) | 34 |
| (b) two queues, the value already reached before the commit | 0.4 |
| (e) two queues, signal pending at encode time, but A finishes before B reaches the wait | 0.4 |
| (d) CPU `waitUntilSignaledValue` (or spin), then commit | 155–165 |

Chains of 16 dependent small command buffers, extra time per link over one command buffer of 16 encoders:

| chain | µs per link |
|---|---|
| 1 queue: separate commits / one commit / + timeline signal / + reached wait / MTLFence | −4 … +0.8 |
| 2 queues, ping-pong signal → wait per link | 29–32 |
| **CB-level timestamp + M4DX's resolve sequence per link** (barrier encoder + fence + `resolveCounterHeap`) | **31.5–32.5** |
| CB-level timestamp + `resolveCounterHeap` with no fence | 31.5 |
| CB-level `writeTimestampIntoHeap` alone | −3.6 … +0.9 |
| encoder-level `writeTimestampWithGranularity` (relaxed) alone | −1.2 … +0.5 |
| encoder-level timestamps, one resolve at the end of the command buffer | 1.9–2.7 |
| **CB-level timestamps, one resolve at the end of the command buffer** | **3.1–3.9** |

What this shows:
- A queue wait costs ~30 µs only when the GPU actually blocks on it, that is, when the queue is idle at the wait
  and the signal comes later. That looks like firmware wake-up latency. An already-satisfied wait costs nothing,
  and so does the per-commit timeline signal.
- A `resolveCounterHeap` in the middle of a command buffer costs the same ~30 µs, with or without its fence. The
  timestamp write itself is free, at command-buffer level as well as in an encoder.
- Under Instruments (Metal System Trace), queue `signalEvent`/`waitForEvent` produce **no** unattributed n/a work
  items at all: traces of the kickbench pair cases have 0.

## 2. Census of HZD's cross-queue waits (tools/replay/queuewaits.py)

From the capture: was the waited value already visible to the CPU (`GetCompletedValue` result, completed CPU fence
wait) when HZD called `Wait`? If it was, it was reached in the live run too.

| per frame (hzd3 / hzd4, 60 frames each) | waits |
|---|---|
| q0 direct waits f2 (copy queue), value already seen by the CPU | 2.10 / 2.05 |
| q2 compute waits f2 (copy queue), already seen (an old value, 56768) | 2.00 / 2.00 |
| q0 direct waits f3 (compute queue): HZD CPU-waits for it right before | 1.00 / 1.00 |
| q0 direct waits f2: the copy queue's latest signal, submitted earlier in the frame but not yet seen | 1.00 / 1.00 |
| **total** | **6.10 / 6.05** |

- 5 of the ~6 waits per frame are on values that were already reached, which costs nothing (§1, b).
- The one possibly pending wait gates the frame's last direct submit (27 lists). It waits for a single
  buffer→texture copy that the copy queue got before the direct queue's previous 6 submits. Unless the GPU is idle
  at that wait, it is case (e), which is free. The worst case is one ~35 µs hit per frame.
- In the replay, every wait is reached at the call (`queuewaits.py passlog`: 3.05 + 2 + 1 per frame), because the
  replay waits for each fence value the app read.

So cross-queue waits can't explain 2.37 ms/frame. That would take 6 hits of ~400 µs each, on waits that are
already satisfied.

## 3. Where the kick idle comes from (replay traces, hzd4, B2 flags)

`metal_trace.py gaps` on a Metal System Trace of the replay gives 10.5 kick gaps for 1.66 ms/frame (25 % of GPU
idle). `metal_trace.py summary` counts **14.0 unattributed n/a items per frame**, and the trace has exactly
**14.0 "Command Buffer 0:DriverCmdBufLevelTimestamp" encoders** per frame. The capture has **14.0 `EndQuery(TIMESTAMP)`
per frame**, all on the direct queue (7 at a list start, 7 elsewhere). Around each one, the trace shows:

```
DriverCmdBufLevelTimestamp (2 us)  ->  idle 60-130 us  ->  unattributed n/a (1.9 us)  ->  2 us encoder (the barrier/fence encoder)  ->  work
```

Check: a local build with GPU timestamps replaced by the existing CPU-time fallback (one-line diagnostic, not on
this branch: `wire::M4DX_QUERY_TIMESTAMP if env M4DX_DIAG_TS_CPU=1 => {}` before the GPU arm in queue.rs's
`M4DX_OP_WRITE_QUERY`):

| trace, per frame | main + B2 (2 traces) | + no GPU timestamps |
|---|---|---|
| unattributed n/a items | 14.0 / 14.05 | **0** |
| "unattributed kick" idle | 1.578 / 1.662 ms | **0** |
| frame GPU window | 11.94 / 11.98 ms | 11.21 ms |
| cpu-late mid-frame | 4.08 / 4.23 ms | 5.39 ms (the replay is CPU-paced, so freed GPU time becomes waiting for the CPU) |

ABBA × 8 (16 runs each, `--no-images`, same binary, B2 flags, hzd4), median [range] of per-run medians:

| | GPU busy ms/frame | GPU span ms/frame |
|---|---|---|
| GPU timestamps (main) | 5.435 [5.409–5.466] | 8.847 [8.675–8.952] |
| no GPU timestamps | **4.990** [4.970–5.007] (−8.2 %) | 8.485 [8.416–8.721] (−4.1 %) |

Images identical within the replay's noise (worst 0.0041 % of pixels). The busy time falls by 0.445 ms/frame, which
is 14 × 32 µs, the microbenchmark's resolve cost. "Busy" is the union of commit intervals, and the stalls are inside
commits. On the GPU-bound M2 Pro the same 14 stalls show up as 2.37 ms/frame of idle (~170 µs each). Most of that
should come back as frame time, because there the GPU, not the CPU, sets the pace.

## 4. What to do (not done here: timestamps are #152/#163's area)

- Keep `writeTimestampIntoHeap` at command-buffer level. It is free, and it keeps D3D12's "after all earlier work"
  meaning. **Resolve once per command buffer, at its end**: one barrier/fence encoder and one `resolveCounterHeap`
  over the range of slots written in it, or one per contiguous run of the ring. Bench: 3–4 µs per timestamp instead
  of 32. The resolved values are only read after the command buffer completes (ResolveQueryData into READBACK is a
  copy that already waits on the blit stage; it would have to come after the batched resolve, or read the heap
  slots in a later command buffer).
- #152 (in-encoder timestamps) avoids the CB-level write, but still resolves once per encoder. Per the bench, the
  resolve is the costly part, so #152 would only help if it also batches the resolves. #163 batches ResolveQueryData
  copies, which is a different cost.
- Expected: about −0.45 ms/frame of GPU time on the M5 Max replay, and most of the 2.37 ms/frame kick idle on the M2
  Pro (if two thirds of it comes back as frame time, 32.9 → 31.3 ms, HZD ~30.4 → ~32 fps). This is the largest single item in
  s2's idle list.

## 5. Mitigations considered and rejected

- `M4DX_WAIT_ELIDE` (skip `waitForEvent` when the value is already reached): exact (events only increase, and a
  rewind swaps the event), but the GPU cost of a reached wait is 0.4 µs (§1). `opt-cpu2-wait-reached`
  (`research/cpu_profile_hzd.md`) measured the same thing: within noise. Saves ~2 µs of CPU per wait at most.
- `M4DX_QUEUE_MERGE` (put HZD's compute/copy work on the direct MTL4 queue): it would remove at most the one
  possibly pending wait per frame (≤ 35 µs). It needs a fallback whenever a wait targets a signal that isn't
  submitted yet (D3D12 allows that; vkd3d's ping-pong and signal-order tests use it), and on the merged queue a
  wait could only become queue order, which deadlocks when the signal comes later in submission order. It also
  throws away real concurrency (copy uploads next to rendering). The risk isn't worth the gain.
- The per-commit timeline `signalEvent` and the commit feedback handler: free on the GPU (§1). `cpu_profile_hzd.md`
  showed they're cheap on the CPU too.

## Reproducing

- Bench: `clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/kickbench.m -o kickbench && ./kickbench
  40 && ./kickbench 40 20000 2048 512 16`. `./kickbench 100 20000 2048 64 16 <case>` runs one pair case for an
  Instruments trace.
- Census: `tools/replay/queuewaits.py capture <cap>/capture.bin`; `M4DX_PASSLOG=pl.txt m4dx-replay <cap> <out>`, then
  `tools/replay/queuewaits.py passlog pl.txt 60` (W lines now carry the fence value at the call and the queue's
  idle state, and G lines carry the queue id of the `S` lines).
- Trace: `xcrun xctrace record --template 'Metal System Trace' --no-prompt --output t.trace --launch -- m4dx-replay
  <cap> <out> --no-images`, then `metal_trace.py gaps|summary t.trace --process replay --window <frames> --frames
  60`. The window runs from the end of the last ≥ 30 ms GPU idle (setup) to the last interval.

### M2 Pro recipe (to confirm the live share)
1. Live HZD, main + B2 flags: record a 5 s Metal System Trace. In `metal_trace.py summary`, "unattributed n/a
   (count)" should be ~14 per frame. In the trace, every kick should sit right after a
   "DriverCmdBufLevelTimestamp" encoder.
2. Same build with the diagnostic patch from §3 and `M4DX_DIAG_TS_CPU=1`: the kick class should disappear. Compare
   fps against D3DMetal. HZD's own GPU timings (dynamic resolution, if it uses them) then become CPU encode times,
   so this is a measurement build, not a fix.
