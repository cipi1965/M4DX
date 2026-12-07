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

## Open

- What HZD under M4DX does that starts finding 2, and why arm E was clean once. Next step: a live HZD run with
  `M4DX_WAIT_CHECK=1 M4DX_STATS=1` and the native watcher.
- Whether HZD has Waits longer than 4 s (finding 1): `M4DX_WAIT_CHECK` logs `wait_long`.
