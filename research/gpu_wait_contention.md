<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Metal 4 queue waits that the GPU skips (2026-12-07)

Question: while live HZD (under M4DX) loaded the GPU, M4DX's own GPU tests failed without any Metal error:
`fenceevents` ("fence reached before the gate", 800 of 800), `timestamptest` (t1 = 0), `tsordertest` (GPU-resolved
values 0), `readbacktest` (stale readbacks). Without HZD they pass. Could the same thing explain HZD losing a big
wall for seconds at a time on the M2 Pro with M4DX (never with D3DMetal)?

All numbers: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3** (main 0ac6acf), unless marked as the Mac mini's.

## Tools

- `bench/waitrepro.m`: native Metal, no Wine and no M4DX. It has the shape of `tests/fenceevents`. In each round,
  for 16 fences on 3 queues: `[MTL4CommandQueue waitForEvent:gate value:r]`, 0-2 committed command buffers (each a
  dispatch writing `r` to the fence's slot), `signalEvent:f value:r`. The CPU then sleeps 1-2 ms and checks that no
  fence has reached `r` ("early"). It sets the gate, waits for the fences (10 s timeout) and checks the slots
  ("stale"). `classic` does the same in one `MTLCommandBuffer` with `encodeWaitForEvent`/`encodeSignalEvent`.
  Commit feedback errors and CB statuses are counted. Other modes:
  - `block`/`blockc`: one queue (MTL4 or classic) waits for an event nobody signals.
  - `flood`: many MTL4 queues each blocked on an event.
  - `AFTER=n`: after the timeout, gated waits on the timed-out queue and on a fresh one.
  arm64 and x86_64 (Rosetta, like M4DX's unix side) builds.
- `bench/gpuload.m`: a separate process that keeps the GPU at ~100 % with long compute or fragment work.
- `tests/fenceevents/longwait.cpp` (D3D12): a queue Wait that stays unresolved for 6 s.
- In-layer diagnostics, all new: `M4DX_WAIT_CHECK=1`, plus `M4DX_STATS` counters `gpu_errors`, `wait_check_bad`,
  `wait_long` and `wait_gated`.

## Finding 1: Metal 4 silently drops a queue wait after 4 s

`waitrepro block 8000`: an `MTL4CommandQueue` with `waitForEvent:e value:1`, an empty command buffer committed
behind it and `signalEvent:done value:1`. Nothing signals `e`.

| queue | what happens |
|---|---|
| MTL4CommandQueue | `done` reaches 1 after **4000-4002 ms**: the wait is dropped and everything behind it runs. No commit feedback error. A wait released after 3.5 s is honoured. |
| MTLCommandQueue (classic `encodeWaitForEvent`) | The command buffer fails after **5000 ms** with `status 5`, `kIOGPUCommandBufferCallbackErrorTimeout` ("Caused GPU Timeout Error"). Its signal never happens, even after the event is set. |

So an `ID3D12CommandQueue::Wait` that stays unresolved for more than 4 s is dropped by Metal 4 without notice.
Examples: a value the CPU signals later, or a value from another queue's Signal that is held back. Everything the
app submitted after the Wait then runs early. D3D12 has no such limit (the test `tests/fenceevents/longwait` covers
it): on main it fails ("a fence passed the unsignalled gate" after ~4 s).
In the same process, later waits on the timed-out queue and on a fresh queue are honoured again (`AFTER=`).
A timed-out wait did **not** set off finding 2: not with the queue held 20 s afterwards, and not with 64 queues
blocked for 3 s.

## Finding 2: system-wide episodes in which every Metal 4 queue wait is skipped

During some HZD-under-M4DX runs (the other agent's popcheck series `r4-pop`), every MTL4 queue wait in **every
other process** was skipped, in every round. This includes the native `waitrepro`, with 0 or 1-2 command buffers
behind the wait, arm64 and x86_64.

- No commit feedback error. No stale data: the work behind a skipped wait still runs before the signal that
  follows it.
- Classic `encodeWaitForEvent` probes in the same seconds were honoured (0 early, arm64 and x86_64).
- The M4DX tests failed in the same windows, as in the original report: `fenceevents` 800/800, `readbacktest`
  stale, `timestamptest` t1 = 0. They are the in-Wine view of the same thing. `tsordertest`, `timestamptest` and
  `readbacktest` all order a readback or resolve behind a queue Wait or a cross-queue dependency.

Episodes seen (native watcher `waitrepro` every ~2 s, M4DX tests in a loop; HZD runs from `r4-pop/conditions.log`):

| HZD run (arm) | run window | episode |
|---|---|---|
| rC2 (C: M4DX defaults) | 01:18:43-01:20:32 | yes (the tsq agent's catch at 01:19:40) |
| rB2 (B: D3DMetal) | 01:20:56-01:24:36 | none seen (probe at 01:22 clean, test run at ~01:24:50 clean) |
| rC3 (C) | 01:25:03-01:26:47 | yes, from ≤01:25:3x to the HZD exit (probes clean again at 01:26:49) |
| rE3 (E: + RR_NARROW, PRESENT_ASYNC) | 01:27:04-01:28:47 | none (60 probes) |
| rF3 (F: QUEUE_THREADS=1, TS_MODE=cpu) | 01:29:12-01:30:56 | yes, 01:30:04-01:30:56, ~18 s after HZD started, **ending at the HZD exit** |

The Mac mini (M4, macOS 27.0.1, CX 26.3, main 0ac6acf) shows the same: `fenceevents 50` passes 5/5 idle and fails
5/5 (800/800 each) during live HZD gameplay. There it is constant rather than episodic.

GPU load alone does not do it: see "External load" below.

## External load (gpuload, no Wine/M4DX)

`bench/gpuload` in fragment mode (a full-screen 4K RGBA16F triangle with a long ALU loop, ~6.7 ms per command buffer
on an idle GPU, 3 in flight) ran for 75 s at **100 % Device Utilization** (ioreg) with no command buffer errors.
Every ~5 s during the run, these probes executed: native MTL4 (0 and 1 CBs behind the wait), native classic, and
M4DX `fenceevents 50` in a test bottle. **15 of 15 rounds were clean** for each: early 0, PASS (0 failures). Heavy
GPU load from a process that is neither Wine nor M4DX does not trigger the skipped waits. They are tied to the
HZD-under-M4DX process. The Mac mini agrees: no failures during HZD on D3DMetal 3.0 at the same spot, failures
during HZD on M4DX, clean right after HZD exits.

## Why "never with D3DMetal"

On its own, finding 2 reaches every Metal 4 queue wait in the system, including HZD's own: a cross-queue
`Wait` (copy → graphics, async compute → graphics) that the GPU skips lets graphics read a buffer or texture that
the other queue is still writing. That fits a big piece of geometry missing for seconds and then coming back. HZD
under D3DMetal neither triggered an episode here nor uses Metal 4 queue waits as far as one can tell from outside
(observed only: classic `encodeWaitForEvent` is immune, and the D3DMetal arm never showed an episode). Under M4DX,
every D3D12 queue Wait is an `MTL4CommandQueue waitForEvent`.

## What M4DX does when a command buffer fails (task 3)

- `Queue::commit_ended` signals the queue's timeline right after the commit, and D3D12 fence signals are queue-level
  `signalEvent`s. Metal performs both whether the commit's command buffers failed or not. A GPU fault, an invalid
  resource or a timeout therefore leaves the D3D12 fence advancing normally and the results silently stale.
  Before this change only the first 20 errors were printed, and nothing was counted.
- Classic Metal reports a timed-out wait as a command buffer error. Metal 4 reported **nothing** for either the 4-s
  drop or the system-wide skips: the commit feedback of commits behind a skipped wait has `error == nil`. So feedback
  errors can't detect this; only checking the waited event can (`M4DX_WAIT_CHECK`).
- Proposal: count every feedback error (`gpu_errors` in M4DX_STATS) and keep logging past 20 (every power of two).
  Surfacing DXGI_ERROR_DEVICE_REMOVED on feedback errors would be the D3D12-correct reaction to a real fault. It
  doesn't help here, because there is no error to react to, so it isn't done.

## Changes (branch `gpu-wait-contention`)

- `M4DX_WAIT_CHECK=1` (diagnostic, default off): after each queue Wait the queue signals a probe event. When the
  probe fires, a listener checks that the waited fence has the value. It logs "the GPU went past a queue Wait for
  value V after X ms with the fence at F", where X ≈ 4000 means the timeout and a short X means an episode. It also
  logs Waits that took over 1 s on the GPU. Counters `wait_check_bad` and `wait_long`.
- `M4DX_WAIT_GATE=1` (opt-in, queue mode): a Wait goes to the queue's thread like Signal and ExecuteCommandLists.
  The thread holds it, and everything queued after it, on the CPU until the fence has the value or some queue has
  already encoded a GPU signal of it (`Fence::gpu_promised`). Only then does it encode the GPU `waitForEvent`, which
  resolves as soon as that GPU work completes. No GPU wait can then sit unresolved for 4 s on a value that only the
  CPU or a later Signal will provide (finding 1). The app's thread no longer drains the queue at a Wait. This doesn't
  protect against finding 2 for GPU-promised values. Risk: an app thread that drains the queue (synchronous Present,
  ResizeBuffers, queue release) while a gated Wait waits for a value that the same thread signals afterwards would
  block. That is invalid D3D12 usage but possible.
- Every commit feedback error is counted (`gpu_errors`) and logged beyond the first 20.
- The gate waits on the fence's event **as it was at the Wait call** (as the GPU wait does). A first version looked
  up the fence's current event in the loop. It broke vkd3d's `test_fence_ping_pong_deadlock_stress_*`
  ("deadlocked at fence value of 13"), `test_fence_signal_availability_plain` (D3D12 remembers a value reached
  before a CPU rewind) and `test_fence_signal_order_deadlock_stress_*`, because the CPU rewinds there swap the event.

Tests (M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3):
- `tools/run-tests.sh`: 44/44, both by default and with `M4DX_WAIT_GATE=1 M4DX_WAIT_CHECK=1` set for every test.
- New `longwait` (6 s): main FAIL (the fences pass the gate after 4052-4057 ms). `M4DX_WAIT_CHECK=1` logs the three
  Waits as outstanding at 3055 ms and two "went past ... after 4002 ms with the fence at 0". With
  `M4DX_WAIT_GATE=1`: PASS (`wait_gated` 2).
- vkd3d subset `-k 'fence|wait|queue|signal|timestamp|query'` (59 tests): off 55 pass / 1 fail / 2 crash, gate the
  same, with the same tests in each result.
- Full vkd3d (`-j 6`, bottle m4dx-test-a1, `M4DX_WAIT_CHECK=1 M4DX_WAIT_GATE=1`): 562 pass, 28 fail, 4 crash,
  5 timeout of 599. Baseline `pm/m166-off.csv` has 561 pass. The only differences are known flakes:
  `test_sdk_configuration_set_sdk_path` (timeout → pass), `test_sdk_configuration1` (pass → timeout),
  `test_root_signature_embedded` (crash → timeout) and `test_vs_instance_input_nonuniform_workarounds`
  (fail → pass).

## Finding 3: the trigger is M4DX's synchronous Present on app threads without an autorelease pool

Live HZD runs on the M5 Max (40-core GPU, macOS 27.2.1, CrossOver 26.3) with `M4DX_WAIT_CHECK=1 M4DX_STATS=1`
(main 192d4ef + experiment knobs). A native probe (`waitrepro mtl4 5 0 1 0` and `classic`) ran every ~2 s in
another process, over about 80 probes per run: launch, menu, press Continue, load, gameplay, three walks, kill.

| run | setting | native MTL4 probes skipped |
|---|---|---|
| wc1, wc2, ti1 | default (synchronous present) | 46 of 80 each: from the second Continue is pressed until HZD exits |
| wg1 | `M4DX_WAIT_GATE=1` | 46 of 80, the same |
| pa1, pa2 | `M4DX_PRESENT_ASYNC=1` (present on the queue thread) | 0 of 80, 0 of 79 |
| dt1 | experiment: the synchronous `present_now` on a fresh thread per present, joined | 0 of 80 |
| ap1 | experiment: the synchronous `present_now` in an autorelease pool on the app thread | 0 of 80 |
| fx1 | **fix**: every unix call in an autorelease pool (default settings) | **0 of 80** |
| fx0 | fix built, `M4DX_CALL_POOL=0` | skipped from the load press on (HZD also stopped making progress during the load; killed after 6 min) |

- HZD's own Waits are harmless here. The `M4DX_WAIT_CHECK` census during the default runs showed: 8 live fences,
  ~700 Waits/s, essentially all for values **already reached** when encoded (8 unpromised during the load), no Wait
  outstanding past 3 s, none went past, no GPU errors. HZD is not leaving a queue waiting, and finding 1 doesn't
  occur in HZD.
- `M4DX_PRESENT_DEBUG_THREAD=info` (an experiment knob, not merged) logged the presenting thread. At the title
  menu HZD presents from one thread. From the load on, it calls Present from **~14 different job-system threads**
  (the tid changes every frame; QoS 0x15, SCHED_OTHER priority 31, no time-constraint). The episode starts at
  exactly that point.
- These are Wine threads. They never drain an autorelease pool, so whatever Metal and Core Animation autorelease
  during `present_now` (`nextDrawable`, `waitForDrawable`, the present pass, `signalDrawable`, `present`) is kept
  until the thread exits. The queue thread (`M4DX_PRESENT_ASYNC=1`) wraps each op in a pool. A thread that exits
  after one present drains its pool on exit. Both are clean, and so is a pool around the call.
- Which leaked object does it is not pinned down. `bench/presenthop.m` is a native window that presents through an
  MTL4 queue + CAMetalLayer exactly like `present_now`, from one thread, a new thread per frame or a pool of 14,
  arm64 and x86_64, with no pool (`NOPOOL=1`) or with drawables, encoders and command buffers kept alive (`LEAK=1..3`).
  It never triggered an episode. One guess is objc2's autoreleased-return handoff failing under Rosetta, so that the
  objects really sit in the pool, but that is unproven. Other native holders that did not trigger it: 138k
  commits/signals/waits per second, a 16 GB residency set, real-time/FIFO/UI/background threads committing MTL4 work,
  blocked or timed-out waits, 75 s of 100 % GPU load.

Fix: `lib.rs` `with()` (every unix call) runs the call in `objc2::rc::autoreleasepool`. `M4DX_CALL_POOL=0` turns
it off. A pool push and pop per call costs tens of ns (HZD makes a few thousand calls per frame). Tests:
`tools/run-tests.sh` 44/44. Full vkd3d: 561 pass, 29 fail, 4 crash, 5 timeout of 599, the same as `pm/m166-off.csv`
(561), apart from flakes: `test_device_factory` timed out twice while another agent's vkd3d run was active and
passed 2/2 alone with the pool on; `test_sdk_configuration_set_sdk_path` timeout → pass; `test_root_signature_embedded`
crash → timeout. The live frame rate was vsync-bound (~117 presents/s) in every run, so these runs give no
performance comparison: it needs the HZD popcheck and an M2 Pro run.

What this means for the wall on the M2 Pro: during an episode every MTL4 queue wait in the system is skipped,
HZD's included. Under M4DX, HZD's own Waits were for values already reached when encoded, so the Waits themselves
lose nothing. That leaves `waitForDrawable` (also a queue wait) and the other processes. Whether the episode
explains the missing wall needs the M2 Pro with this fix. The M2 Pro round-3 arm D (with `PRESENT_ASYNC`) still
lost the wall 1 time in 3, which suggests the wall has another cause as well.

### Cost of the pool (M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3)

`bench/poolcost.m`: an empty `objc_autoreleasePoolPush`/`Pop` pair costs **4.5 ns** on arm64 and **7.5 ns** under
Rosetta (x86_64, like M4DX's unix side), median of 3 runs of 10M pairs. HZD makes a few hundred to ~2,000 unix
calls per frame (~340 `GetCompletedValue`), so that is at most ~15 µs of CPU per frame. Whatever the calls
autorelease is now freed at the end of each call instead of never; that work existed before too, it just never
ran. The quiet live ABBA of #258 on the M5 Max: fps +0.6 %, Mcycles +0.3 %, `submit_thread_cpu` −5.6 %, i.e. no
cost. A narrower pool (only around the object-creating calls) was prepared and dropped as unnecessary.

## Open

- **Which leaked object triggers the episode**, and a native reproducer (presenthop doesn't trigger it yet). This
  is what an Apple Feedback report would need: one process keeping some autoreleased Metal/Core Animation object
  from a present alive makes Metal 4 queue waits in *other* processes pass unresolved, silently, while classic
  waits keep working. Next step to pin it: in M4DX, with `M4DX_CALL_POOL=0`, pool and drain individual pieces of
  `present_now` (nextDrawable, waitForDrawable, the present pass and its encoder, signalDrawable, `present`) one at
  a time, live, until the episode stops, and then reproduce that object's lifetime in bench/presenthop.m.
- M2 Pro / Mac mini: does the fix (or `M4DX_PRESENT_ASYNC=1`) remove the episodes there, and the missing wall?

## Finding 3: a deep backlog of commits on two queues waiting for each other stalls in Metal itself (2026-12-22)

vkd3d's `test_fence_ping_pong_deadlock_stress_{plain,shared}` fails now and then on main, and 48 of 48 times with 6
copies running (stuck at about 455-523 of 4096). `bench/commitlimit.m` has the same shape in native Metal 4, without
Wine or M4DX. Machine: **M5 Max 40-core GPU (Mac17,6), macOS 27.2.1**; one run of each case.

| case | result |
|---|---|
| 1 process, empty commits, all 2048 iterations in flight | done in 0.39 s |
| 6 processes, empty commits, all in flight | **6 of 6 stuck**, five at 549-567 and one at 2805 of 4096; barely moving 5 s later; no commit errors |
| 6 processes, no empty commits, all in flight | done in 2.3 s |
| 6 processes, empty commits, at most 128 iterations in flight | done in 0.84 s |

- The last case makes the same commits and waits as the stuck one, so the backlog depth is what matters. Everything was
  submitted and no signal was missing. Which Metal or kernel resource runs out isn't known, nor the exact threshold.
- "No empty commits" isn't a fair control: a queue `signalEvent` doesn't wait for a `waitForEvent` that no commit
  follows, so queue B never waits there. The same goes for `M4DX_GPU_EVENT=0` (0 of 48 stuck in vkd3d): it passes
  because it skips the dependency, not because it is more correct.
- So this vkd3d failure isn't evidence of an M4DX fence bug. It takes thousands of commits in flight.
- `bench/sigorder.m` (same machine): a GPU `signalEvent` with a lower value doesn't lower a shared event, and two
  signals on one queue landed in order in 2000 of 2000 rounds, for `MTLEvent` and `MTLSharedEvent`.

## Wait gate, second look (2026-12-23, branch `gate-default`)

From the code and unit tests (M5 Max 40-core GPU, macOS 27.2.1); no game or vkd3d run yet.

**Rule.** Hellblade standing still, M2 Pro, macOS 27.2.1, 2026-12-20, median of 3 runs, gate off -> on:

| rule for releasing a Wait to the signalling queue's GPU event | fps | p99 ms | 1 % low | wait_gated in 2 s |
|---|---|---|---|---|
| any promise (802a004) | 89.4 -> 91.3 | 14.7 -> 19.8 | 62.9 -> 48.2 | 301, 8 ms |
| not while that queue's thread holds a Wait (733d87d), run 1 | 89.3 -> 91.8 | 16.1 -> 20.2 | 58.7 -> 46.5 | |
| the same, run 2 | 88.8 -> 93.1 | 15.7 -> 19.6 | 60.9 -> 49.1 | 309, 9 ms |
| never (d9f88a2) | 90.4 -> 91.5 | 16.2 -> 15.1 | 57.6 -> 60.5 | 677, 2433 ms |

- Proven: 733d87d misses a Wait still queued ahead of the promised Signal while the thread encodes what comes before it.
  Now such a Wait refuses the release unless it can be resolved itself (`gate.rs`, `Waits::advance`).
- Not proven: that this is what makes Hellblade's tail. Against it: only 8-9 ms in 2 s are held at all, so the Waits
  that need the CPU are short. Two other differences between the arms fit too. "Never" also holds each Wait until the other
  queue's GPU work is done, as a Signal that only forwards never counted as encoded, so the queue has no GPU wait pending at
  all; and with the gate the app's thread no longer drains the queue at each Wait, which paces it.
- `M4DX_STATS=1` tells: `gate_refused_ahead` counts what the new rule catches and the old one didn't, `gate_late_hold`
  (with `M4DX_WAIT_GATE=owner`) how often and how long a queue held a Wait ahead of a Signal already relied on. Both
  near 0 in Hellblade: the hypothesis is wrong, and the rule can't fix the tail.

**Deadlock.** Wait, Present, then the CPU Signal of the waited value on one app thread: the synchronous Present drains the
queue, whose thread holds the Wait for good. The same with a queue release. A hold now ends 5 ms after an app thread blocks on it.

**Rewinds.** A GPU signal pending at a rewind was forwarded by a listener on the replaced event, so raising that event
for a later CPU Signal would have forwarded it early. It now lands when the signalling queue's timeline event reaches the
last commit before it, which the queue signals just ahead of the fence. Nothing listens for it on the fence's event, so the
replaced event can get every value the fence takes. Unit tests that fail on ed0092d: `device.rs`, `fence_tests`.

- Exception, `M4DX_GPU_EVENT=0`: a Signal right after a Wait with no commit between keeps the old behaviour. The timeline
  doesn't tell when it lands: on an idle M5 Max (native probe) a queue `signalEvent` does wait for an earlier `waitForEvent`
  that no commit follows, unlike the case under GPU load in research/compute_sideq.md.
- Left as it was: a rewind with nothing pending takes the replaced event to u64::MAX at once, so a GPU Wait on it for a
  value the fence never had is released early; D3D12 would keep it.
