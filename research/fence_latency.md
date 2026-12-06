<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Fence completion → app wake-up latency (2026-12-06)

Question: live on the M2 Pro, HZD's "cpu-late mid-frame" GPU idle is ~2 ms/frame under M4DX and ~0.05 ms under
D3DMetal. HZD makes the CPU wait for each of its two async-compute submits per frame (~100 `GetCompletedValue` polls,
then `SetEventOnCompletion` + a wait; `research/async_compute.md`). If M4DX delivers fence completion to the app
late, the app submits late and the GPU idles. How late is it, where does the time go, and can we cut it?

All numbers: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**, bottle with `WINEMSYNC=1` (as the HZD bottle).

## Method

- `tests/fencelat` (D3D12, runs in a bottle): each iteration submits a 32 MB buffer copy on a compute queue
  (~0.2 ms of GPU work, HZD's compute submits are 0.05-0.1 ms) between two timestamp queries, then
  `Signal(fence, n)`, and waits in one of four ways: `poll` (tight `GetCompletedValue` loop), `hzd` (100 polls, then
  `SetEventOnCompletion(event)` + `WaitForSingleObject`), `event` (the event at once), `block`
  (`SetEventOnCompletion(n, NULL)`). Latency = when the app saw the value − the end timestamp, converted to the
  QPC clock with `GetClockCalibration` taken right after each wait. The end timestamp comes before the end of the
  command buffer (the deferred `ResolveQueryData` copy and the shared-event signal follow it), so every D3D12 number
  includes ~30-40 µs of GPU-side tail that the native numbers below don't.
- `bench/fencelat.m` (native Metal, arm64 and x86_64 under Rosetta like our unix side): the same copy, latency from
  the command buffer's `GPUEndTime` to: `spin` on `signaledValue`, `waitUntilSignaledValue`, a `notifyListener` block
  waking a pthread condvar waiter (M4DX's FENCE_NOTIFY shape), `addCompletedHandler`.
- Per-hop split: a temporary trace (unix: listener block → event thread woken; PE: event thread back from the unix
  call → events set; the app's QPC per iteration), joined offline. Not kept in the tree.

## Results

Native Metal, GPUEndTime → CPU sees the value (median µs, 300 iterations):

| | spin | waitUntilSignaledValue | listener + condvar | completed handler |
|---|---|---|---|---|
| arm64 | 35.9 | 60.0 | 74.0 | 72.0 |
| x86_64 (Rosetta) | 34.5 | 64.0 | 84.4 | 79.8 |

`signaledValue` costs 1-2 ns per read.

M4DX, end timestamp → app sees the value (median of 6 interleaved runs × 300 iterations, ABBA; run spread in
brackets):

| `M4DX_FENCE_FAST` (experiment) | poll | hzd | event | block |
|---|---|---|---|---|
| off (main) | 66-75 (earlier sweep) | **111.2** (99-132) | **111.2** (98-131) | **74.7** (66-95) |
| `qos,kernel` | | 114.9 (103-134) | 113.6 (103-133) | 75.6 (67-97) |
| `spin=300` | | 123.7 (104-131) | 122.1 (104-129) | 87.0 (68-95) |
| `qos,kernel,spin=300` | | 121.4 (105-135) | 120.1 (104-133) | 84.8 (70-97) |

`GetCompletedValue` costs **0.03 µs** per call (a unix call is a plain in-process call here), so HZD's ~100 polls
cost ~3 µs; they finish long before the GPU work and HZD always ends up in the event path.

Where the ~111-123 µs of the event path go (trace run, medians, n = 199):

| hop | µs | whose |
|---|---|---|
| end timestamp → command buffer end → event signalled and visible to the CPU | ~70 (poll floor; native spin from GPUEndTime is 35) | Metal + the CB tail |
| event visible → listener block runs | ~50 (native listener − native spin) | Metal (`MTLSharedEventListener` dispatch) |
| listener block → M4DX fence-event thread awake (unix condvar) | 4.8 | M4DX |
| back to the PE side → `fire_all` → `SetEvent` → app thread awake | 17.7 (the app wakes inside `SetEvent`; all of `fire_all` 27.7) | M4DX + Wine msync |

So M4DX itself adds ~23 µs per wait on top of Metal's own notification path, and the whole chain is within ~25 µs
of a native Metal app that uses a listener. The `block` path (`waitUntilSignaledValue` in the unix call) is at the
native kernel-wait floor.

## Levers tried (all behind `M4DX_FENCE_FAST`, none kept)

- `qos`: the fence-event thread at `QOS_CLASS_USER_INTERACTIVE` — no change.
- `kernel`: the event thread blocks in `waitUntilSignaledValue` on the pending watch instead of a listener and a
  condvar (native: 64 vs 84 µs) — no measurable change (114 vs 111 µs, inside the run spread).
- `spin=<us>`: the event thread polls the watched events for up to N µs before sleeping — **worse** (+10 µs: a
  spinning Rosetta thread competes with the app and the queue thread).
- `listener`: the listener on a user-interactive global queue — no change (145 vs 119-134 in a single sweep).
- `shm`: `GetCompletedValue` reading a value kept current by a listener on every GPU signal, no unix call — 6 ns
  instead of 30 ns per call, but the poll path's latency got **worse** (152 vs 57 µs median): the value only moves
  when Metal runs the listener (~50 µs), while the unix call reads `signaledValue` directly. Needs a wire change
  (a new call) too. Dropped.
- Signalling the Win32 event from the completion handler itself: not possible without a Wine thread (the listener
  runs on a GCD thread with no TEB); the remaining PE-side hop is ~18 µs anyway.

## Conclusion

Fence completion → app wake-up costs ~0.11 ms per wait, of which M4DX's part is ~0.02 ms. HZD waits 2-2.5 times per
frame, so the whole chain is ~0.25-0.3 ms/frame and M4DX's own share ~0.05 ms. That can't explain a 2 ms/frame
"cpu-late mid-frame" idle. The remaining candidates are on the submit side: the queue thread arriving late
(`research/arm64.md` §4), and `ID3D12CommandQueue::Wait` draining the queue thread on the app's thread (below).

## Queue Wait without the drain (tried, not kept)

In queue mode (the default) `ID3D12CommandQueue::Wait` first drains the queue's submit thread, then encodes the
wait on the caller's thread, so the app's thread blocks until every earlier submit of that queue is encoded and
committed. HZD calls ~6 Waits per frame on its submitting thread (one right before the frame's big direct-queue
ECL). In the hzd3 replay every one of them is for a value already reached (M4DX_STATS: 195 `wait_skipped`, 0
unreached), and the caller-thread time in QUEUE_WAIT was 108 ms over the 60-frame window without a skip vs 0.25 ms
with it; `M4DX_WAIT_SKIP_REACHED=1` (#230) already removes exactly these.

For the unreached case (live, when the CPU runs ahead of the GPU, e.g. GPU-bound on the M2 Pro) a non-blocking Wait
was tried: an op on the waiting queue's submit thread, encoded between the commits queued before and after it, the
caller not blocking. Two producer rules:
- queue it when a queue Signal of at least the value was already *called* (so its producer is earlier in call order);
- queue it only when that signal is already *on an MTL4 queue* (`signalEvent` done, not just queued on a thread).

Both deadlock vkd3d's `test_fence_ping_pong_deadlock_stress_plain/_shared` (3 runs of each, every time: "Threads
deadlocked at fence value of 2", and the test's CPU `Signal(fence, UINT64_MAX)` doesn't free them), the same failure
the queued waits of #208 hit. The rest of the suite was unchanged (559 pass with the first rule: the two ping-pong
tests fail, `root_signature_embedded` crash → timeout, a known flake). Placing the wait on the caller's thread
*without* the drain (earlier in the MTL4 queue than the submits queued before it) is stricter than D3D12 but can
deadlock on the GPU when the producer itself waits on one of those earlier submits. So the drain stays; for reached
values #230's skip is the lever, and the replay can't show anything more (it has no unreached Waits).

## What this leaves for the 2 ms "cpu-late mid-frame" idle

Not the fence → app chain (~0.05 ms/frame of M4DX's own time on the M5 Max). Candidates, in order: the submit
thread arriving late at the GPU (`research/arm64.md` §4: the replay's GPU span vs busy gap), queue Waits draining
that thread on the app's thread (#230's skip, opt-in, live A/B pending), and the app's own CPU time between its
fence wait and its next submit. A Metal System Trace of a live M2 Pro run that marks our fence-event thread's
`SetEvent` and the next ECL commit would split the last two.
