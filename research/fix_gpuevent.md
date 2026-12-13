<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# M4DX_GPU_EVENT: no shared-event signals on the app's queues (2026-12-07)

Question: research/m3vm4_copyts.md §3 found that on the M2 Pro (Apple8) every `MTLSharedEvent` signal a queue
encodes leaves 10–23 µs of GPU idle (~0 on the M5 Max), and a queue wait on a shared event whose value was signalled
just before costs ~30 µs on MTL4. A non-shared `MTLEvent` signal or wait costs ~0 on both. M4DX signals a shared event
after every commit and at every fence Signal. Which of those does the CPU need, and what does dropping the rest buy?

Machines:
- **M2 Pro 16-core GPU (Apple8), 32 GB, macOS 27.0.1, replay x86_64 under Rosetta** (the target).
- **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3** (control, correctness, tests, vkd3d).

Branch `fix-gpuevent` from main 98dcb4b. Opt-in: `M4DX_GPU_EVENT=1`; off, the queue and fence code paths are main's.

## Summary

- On hzd4, M4DX encodes **50.0 `MTLSharedEvent` signals per frame**: 28.0 queue-timeline signals (one per commit)
  and 22.0 app fence Signals. No GPU work ever waits on the timeline; the CPU reads it. The fence signals are
  read by the CPU and by other queues' Waits.
- With `M4DX_GPU_EVENT=1`: **0 shared-event signals per frame** in steady state. The CPU learns about commits from
  their feedback handlers, fences get their values through a CPU forward, and Waits between M4DX's own
  queues use each fence's non-shared `MTLEvent` (22.0 signals per frame, free).
- **M2 Pro, hzd4 replay, 44 interleaved rounds in three sessions:** GPU busy **−1.5 %** and Mcycles **−1.7 %** per
  frame vs main (pooled paired medians, IQR −2.8 to −0.3 %; ~0.2 ms of ~13.9 ms; below main in 36 of 44), clock
  1382–1387 MHz in every arm. Per session −3.0 %, −1.3 %, −1.6 %. Flag off = main within noise.
- **M5 Max:** no change (signals are free there), as expected.
- Correctness: hzd3/hzd4 images within replay noise; all 49 run-tests pass on and off (fenceevents, synctest,
  copysynctest, readbacktest, longwait-gate, tsordertest, timestamptest, latency, presentorder …); vkd3d on = off =
  baseline (see below). A first version deadlocked vkd3d's two `test_fence_ping_pong_deadlock_stress` tests;
  the fix (one owner queue per GPU event) is in.

## Every shared-event signal and wait M4DX encodes

| where | event | encoded | what for |
|---|---|---|---|
| `queue.rs` `commit_ended` | the queue's timeline (`MTLSharedEvent`) | **signal after every commit** | CPU only: allocator reuse (`begin`), upload ring and encode contexts (`window`), lists encoded at Close kept alive (`inflight`), the ExecuteCommandLists idle skip (`ecl_barrier_wanted`), `wait_idle` (fence rewinds, SetPredication / emulated ExecuteIndirect splits, M4DX_SYNC/VERIFY_COPIES, present-verify, teardown, capture), timestamp CPU jobs (`timestamps::Batch::reached`), deferred releases (`Device::release_after_gpu`). No GPU wait on it anywhere. |
| `queue.rs` `signal_gpu` | the fence's `MTLSharedEvent` | **signal per ID3D12CommandQueue::Signal** | CPU: GetCompletedValue (FENCE_GET), SetEventOnCompletion (FENCE_NOTIFY listener, the PE side's fence-event thread), ID3D12Fence waits (FENCE_WAIT), the replayer's fence waits; the timestamp jobs of earlier commits are written before any of these returns. GPU: other queues' Waits. |
| `queue.rs` `wait_gpu` | the fence's `MTLSharedEvent` | **wait per ID3D12CommandQueue::Wait** | Cross-queue dependency, or a value the CPU will signal. |
| `queue.rs` `wait_check` | a probe `MTLSharedEvent` | signal per Wait | Only with `M4DX_WAIT_CHECK=1` (diagnostic). |
| `device.rs` `debug_read_*`, `capture.rs` `Stager` | private queue + event | signal + CPU wait | Test hooks and capture mode, on their own queues. Not on the app's queues. |

hzd4 per frame (frames 5–59, M4DX_STATS): 28.0 commits, 22.0 Signals (the direct queue signals two fences after
each ExecuteCommandLists, the copy queue one), 6.1 Waits. In the replay every Wait is on a value the fence already
has when it is encoded (363 of 363 in a passlog run): the replayer waits on the CPU for each value the app saw. So
the replay measures the signals only; the Wait side matters live.

## What the flag does (`src/unix/src/gpuevent.rs`)

- **Timeline.** Not signalled. `gpuevent::Timeline` is the CPU's view of it: each commit's feedback handler reports
  its value, and the timeline is the highest value below which every commit has reported (MTL4 commits may complete
  out of order, so it waits for gaps). Every reader of the timeline above reads that; `wait_idle` waits on it with a
  condvar.
- **Fence Signal on a queue.**
  - The queue signals the fence's non-shared `MTLEvent` (its *GPU event*) if it owns it (below).
  - It registers a *forward* on its timeline: once the timeline reaches the commit the Signal follows, the CPU sets
    the fence's shared event to the value. That runs in the commit's feedback handler, after the commit's timestamp
    jobs, so a CPU observer that sees the value finds the jobs written (the same order cpu-mode timestamps rely on).
  - Every CPU observer keeps reading the shared event, unchanged.
  - A Signal right after a Wait with no commit between commits an empty command buffer first, so that the forward's
    commit comes after the Wait (0.04 per frame on hzd4).
- **Fence Wait on a queue.** On the GPU event if a GPU signal of at least the value was asked for on it (recorded at
  the Signal *call*, before the signalling queue's thread encodes it), the fence hasn't reached the value, and the
  event is single-owner. Otherwise on the shared event, as before, and the Wait is recorded on the fence.
- **One owner per GPU event.** Only the first queue that signals a fence signals its GPU event. If another queue
  signals the fence too, its Signals don't, and no new Wait uses the GPU event. A CPU Signal (rewind or not)
  replaces the GPU event: the CPU can't signal a non-shared event. Signals already asked for still signal the event
  they were promised on.
  - Why: a first version let any queue signal the GPU event. In vkd3d `test_fence_ping_pong_deadlock_stress`,
    queue A waits on the shared event for B's odd values, B waits on the GPU event for A's even ones. A's wait was
    released by the CPU forward of B's signal 1 (from B's commit feedback) before B's GPU signal of 1 had run. A's GPU
    signal of 2 landed first, B's 1 then lowered the event to 1, and B's wait for 2 never ended. With one owner, the
    GPU event's signals come from one queue, in that queue's order.
- **When the shared event is still signalled on the GPU.** A Signal also signals the fence's shared event on the GPU
  (after the queue timeline, so the timestamp jobs of its commits are due when a CPU observer sees the value), as
  without the flag, when a queue Wait on the shared event hasn't been satisfied yet or the fence has more than one
  signalling queue. Otherwise the forward would put a CPU round trip (~50–100 µs) between the queues: a second
  version that always forwarded made vkd3d `test_fence_signal_order_deadlock_stress` take 30 s instead of 13 s alone,
  and time out (60 s) under `-j 6`. hzd4 never takes this path (its fences have one signalling queue each, and its
  Waits are already reached when encoded).
- **Rewinds.** As without the flag: a fresh shared event at the lower value. Forwards still pending also set the old
  shared event, and the last one takes it to u64::MAX (as pending GPU signals on the old event do without the flag).
- Stats (count only): `shared_signals`, `shared_waits`, `gpu_event_signals`, `gpu_event_waits`,
  `gpu_event_empty_commits`.

Residual risk: a Wait encoded on the GPU event for a value that a CPU Signal or another queue later provides first,
while the owner's promised signal depends on that Wait: a dependency cycle broken only by the other source. D3D12
allows it; M4DX would wait for the owner. No test or HZD trace does this; the flag stays opt-in until a live HZD run.

## Signals per frame (hzd4, frames 5–59)

| | main / flag off | `M4DX_GPU_EVENT=1` |
|---|---|---|
| `MTLSharedEvent` signals | **50.0** (28.0 timeline + 22.0 fence) | **0** |
| non-shared `MTLEvent` signals | 0 | 22.0 |
| empty commits (Signal right after Wait) | 0 | 0.04 |
| Waits encoded | 6.1, all on the shared event, all already reached | 6.1, the same |
| commits | 28.0 | 28.1 |
| ExecuteCommandLists barriers (`X` in the passlog, whole run) | 490 | 497 |

The ExecuteCommandLists idle skip now learns from feedback handlers instead of the event; it skipped about as often.

## M2 Pro: hzd4 replay A/B

`m4dx-replay hzd4 out --no-images --uav-barriers`, `M4DX_STATS=1 M4DX_STATS_GPUFREQ=1`, MSC 4.0b3 from
`out/m3vm4/msc-4.0b3`, dxilconv copied from this Mac. Arms: main 98dcb4b, this branch with the flag off, with it on.
One gpu.lock hold per round, arm order rotated and reversed every other round, AC power checked before every run.
Busy and span: mean over frames 5–59 per run; MHz: the stats window of those frames; Mcycles = busy × MHz. No round
dropped: every arm ran at 1367–1387 MHz.

The three versions of the branch encode the same GPU work for hzd4 (its fences have one signalling queue each and
its Waits are already reached, so the one-owner rule and the shared-signal fallback never trigger: same counters,
0 shared signals). Two sessions:

| session | rounds | main busy / Mcyc | off busy / Mcyc | **on busy / Mcyc** | on vs main, paired busy [IQR] | on vs main, paired Mcyc [IQR] |
|---|---|---|---|---|---|---|
| A (second version) | 10 | 13.922 / 19.30 | 13.857 / 19.19 | **13.605 / 18.78** | **−2.97 %** [−3.27, −0.92] | **−3.01 %** [−3.34, −1.04] |
| B (final version, before the rebase) | 22 | 14.025 / 19.44 | 14.031 / 19.45 | **13.891 / 19.25** | **−1.31 %** [−1.95, −0.30] | **−1.36 %** [−1.96, −0.35] |

(ms/frame; Mcycles/frame.) Flag off vs main: +0.35 % (A), +0.16 % (B), i.e. equal. On was below main in 9 of 10
rounds in A and 18 of 22 in B. The first version gave −2.58 % busy / −2.69 % Mcycles in another 10 rounds.

Session C (12 rounds, after the M2 Pro had run the Hellblade live series) put the second (v2) and final (v3)
binaries side by side with main and the final one off. Busy ms/frame: main 13.725, v2 on 13.621, v3 on 13.649, v3 off
13.902 (Mcycles 19.02 / 18.87 / 18.91 / 19.26). Paired vs main: v2 on −0.44 %, v3 on −1.62 % [IQR −2.87, +0.56],
v3 off +1.14 %; v3 on vs v2 on −1.52 % [IQR −1.76, +0.77]. Since v2 and v3 send the same GPU work, the spread between
sessions and between the two equal arms (~1–1.5 %) is this machine's noise level.

**Pooled over the 44 rounds** (A, B and C's v3 on, each paired with its own main and off run): on vs main busy
**−1.51 %** [IQR −2.79, −0.30], Mcycles **−1.70 %** [IQR −2.85, −0.35], below main in 36 of 44; on vs off busy
−1.90 % [IQR −3.23, −1.04], 37 of 44. Per-run numbers: bench/results/fix-gpuevent-m2pro-hzd4.csv.

~0.2 ms/frame (0.13–0.32 per session) for 50 signals is ~4 µs each, below the bench's 10–23 µs per signal (one CB per signal there).
The replay's span doesn't move (+0.3 to +1.7 % per session, within its noise): the replayer is CPU-bound (~20 ms of CPU per
frame on the M2 Pro), so the GPU idle that goes away shows only in busy time. The flag-on CPU time per frame was
+0.9 % / +1.8 % (forward bookkeeping and the feedback-handler timeline; not profiled).

## M5 Max: hzd4 replay A/B (control)

Same arms and command (final version, before the rebase), 8 rounds. Another agent's vkd3d run started during
rounds 1 and 5 (all three arms of each); their clocks stayed within 10 %, so they are kept.

| arm | busy ms/frame | MHz | Mcycles/frame |
|---|---|---|---|
| main | 4.731 | 1602 | 7.53 |
| flag off | 4.725 | 1602 | 7.54 |
| flag on | 4.755 | 1612 | 7.60 |

Paired: off vs main −0.08 % busy; on vs main −0.39 % busy [IQR −1.29, +0.53], −0.33 % Mcycles: no change.

## Correctness

- Images (M5 Max, hzd3 and hzd4, one run each, worst frame % of pixels changed at tol 8):

  | capture | off vs on | off vs off (noise) | off2 vs on |
  |---|---|---|---|
  | hzd4 | 0.0064 % | 0.0032 % | 0.0049 % |
  | hzd3 | 0.0089 % | 0.0058 % | 0.0098 % |

  Same order as two flag-off runs: replay noise. The timestamp CPU jobs ran the same (`ts_cpu_jobs` 770 per run,
  on and off).

- `tools/run-tests.sh`, bottle m4dx-test-a1: 49 of 49 pass with the flag on and with it off (bridgeprobe … synctest, copysynctest,
  rrnarrowtest, timestamptest/tsordertest/readbacktest in cpu and cb mode, latencytest, fenceevents,
  fenceevents-gate, longwait-gate, fencelat, presentorder ×4, cargo-unix, cargo-planner).
- vkd3d-proton (`tools/run-vkd3d.py -j 6`, m4dx-test-a1) vs pm/m166-off.csv (561 + known flakes):

  | run | pass | vs baseline |
  |---|---|---|
  | flag on | 563 / 599 | = (the 2 extra passes are the known `test_sdk_configuration_*` flakes) |
  | flag off | 563 / 599 | = (same) |

  The two earlier versions failed here: the first (any queue signals the GPU event) deadlocked
  `test_fence_ping_pong_deadlock_stress_{plain,shared}`; the second (forward only) timed out
  `test_fence_signal_order_deadlock_stress_{plain,shared}` and, in the same run, failed
  `test_fence_pending_signal_cpu_rewind_{plain,shared}` and `test_fence_signal_availability_shared` (all three
  pass alone with that build; they ran next to the stuck stress test).

## After the rebase on main 0154ae9 (#267 TEX_USAGE_NARROW, #268 ENC_FOLD, #269 TS_INLINE, #271)

Only `stats.rs` conflicted (slot numbers); no event path changed (TS_INLINE reads no timeline value of its own).
- hzd4 image runs, `M4DX_ENC_FOLD=1 M4DX_TS_INLINE=1 M4DX_GPU_EVENT=1` vs all off: worst 0.0026 % of pixels; vs
  ENC_FOLD+TS_INLINE without GPU_EVENT: 0.0012 %. 0 shared signals, 1211 GPU-event signals, 770 timestamp CPU jobs
  (as without GPU_EVENT), 547 inline stamps (537 without; which stamps go inline follows the ExecuteCommandLists
  idle skip, which is timing-dependent either way).
- `tools/run-tests.sh`: 52 of 52 pass, on and off.
- vkd3d, the fence/sync/queue/wait/signal/timestamp/query tests (58): 55 pass on, off and in the baseline, no test
  differs.

## Not done

- No live HZD run. The replay waits are all already reached, so the live Wait side (cross-queue waits on the GPU
  event instead of the shared one, ~30 µs each on MTL4 when not reached) and the fence-visibility latency (feedback
  handler instead of the event) are unmeasured. A live popcheck on the M2 Pro with `M4DX_GPU_EVENT=1` comes before
  making it the default.

## Reproduce

```
M4DX_GPU_EVENT=1 M4DX_STATS=1 m4dx-replay hzd4 out --no-images --uav-barriers   # shared_signals 0, gpu_event_signals ~22/frame
M4DX_GPU_EVENT=1 M4DX_PASSLOG=pl.log m4dx-replay hzd4 out --no-images --uav-barriers   # Wg / Ws <value> <fence>: Wait on the GPU / shared event; Ge: empty commit
```

## 2026-12-13: Waits hold back the feedback the forwards come from (branch `fix-gpuevent-order`)

Machine: M5 Max 40-core GPU, macOS 27.2.1 (26B131), CrossOver 26.3. Found while chasing a GPU page fault in Hellblade
(UE 4.25, AMD adapter ids, async compute) on the M2 Pro that only `M4DX_GPU_EVENT=0` avoided.

- **Metal 4 holds back commit feedback behind a pending queue wait.** A command buffer still running when a
  `waitForEvent` is encoded after it on the same MTL4 queue reports its feedback only when that wait ends: the GPU
  finished it long before (`bench/fwdhold.m`: 9 of 20 frames 4 s, `GPUEndTime` 4 s in the past; without the wait,
  < 25 ms per frame). A command buffer that had already finished, or one behind an earlier wait, reports normally
  (native probes, not kept).
- Everything else the flag relies on held on the M5 Max: non-shared `MTLEvent` waits encoded before the signal,
  gated, interleaved or after two commits order and show memory correctly (`bench/gpuevorder.m`, 0 bad of 400,
  also under Rosetta); Metal keeps a non-shared event alive for pending queue operations (a shared one it doesn't:
  the fence-release fix).
- **Effect.** The forwards (fence values to the CPU) and the queue timeline come from feedback, so a Signal followed
  on its queue by a pending Wait stays invisible until the Wait ends. If the app needs that Signal to provide the
  waited value (it waits for the fence, then signals the value another queue waits for), Metal drops the GPU wait
  after 4 s, and the work behind it runs before what it waited for. `tests/sync/waitfeedback.cpp` on main 5ea3db2:
  every round 4.0 s and a stale read; `M4DX_GPU_EVENT=0` passes.
- **Fix.** `Queue::flush_before_wait`: before a Wait that may block (the GPU event's, or a shared event below the value),
  if forwards of commits that haven't reported are pending and not yet signalled on the GPU, the queue signals its
  shared timeline and those forwards' shared events on the GPU, as the shared path does. Each forward is signalled on
  the GPU at most once (a second signal, behind the Wait, could land after another queue raised a reused fence).
  `Timeline::value` / `wait` read the timeline event once signalled so. HZD (Waits already reached) is unaffected.
  `M4DX_GPU_EVENT_FLUSH=0` is main's behaviour.
- A first attempt (Waits on shared events, Signals then shared) deadlocked `tlvasynctest pool` the same way, through
  the forward-only Signals that raced the Wait call: the same mechanism, on more Waits.
