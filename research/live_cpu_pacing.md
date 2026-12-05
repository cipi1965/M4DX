<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Live HZD: CPU, threads and frame pacing, M4DX vs D3DMetal (2026-12-05)

Every number on this page: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**. HZD (x86_64 under Rosetta) in
Wine, same save and scene, still camera. M4DX is main b163663 with `M4DX_STATS=1`. Both runs were launched with
`tools/hzd.sh` (the D3DMetal run with `CX_GRAPHICS_BACKEND=d3dmetal`) and recorded with Instruments' Game
Performance template, `xctrace record --attach`, 10 s each. This is analysis only: D3DMetal was observed through its
threads, its exported symbols in backtraces and its Metal calls. It was not disassembled.

## Limits of the data (read first)

- **The traces keep only the end of the recording.** The template's ring buffer kept the high-rate tables (CPU
  samples, context switches, thread states, presents, GPU intervals) for only the last **275 ms (M4DX, 19 presents)**
  and **192 ms (D3DMetal, 10 presents)** of the 10 s. Only `SystemCPUUsage` covers all 10 s. Every trace number
  below comes from that short window. For M4DX, the 2-s `M4DX_STATS` windows in hzd.log cover the untraced run.
  D3DMetal has no equivalent log.
- **Tracing slows the game down a lot.** M4DX runs at 9.1 ms per frame untraced and 14.1 ms (mean) while traced. The
  template records about 265,000 context switches per second, each with a backtrace. Use the traced numbers to
  compare the two backends and to see where time goes, not as absolute frame times.
- **PE code cannot be attributed.** Under Rosetta, most CPU samples have a 2-frame backtrace whose leaf is an
  address in Rosetta-translated code with no image. This covers the game, M4DX's d3d12.dll and Wine's PE DLLs alike.
  Mach-O code called from it (m4dxbridge.so, ntdll.so, Metal/AGX, D3DMetal) has full stacks. So the M4DX PE side
  cannot be separated from game code in the profile, and its share below comes from reading the code.

## 1. Frame rate and pacing

| | M4DX untraced (hzd.log, t=186-212 s, 3,073 frames) | M4DX traced window | D3DMetal traced window |
|---|---|---|---|
| frame time | mean 9.11 ms (109.8 fps); 2-s windows 105-112 fps | median 12.6, mean 14.1, p95 18.4, max 19.6 ms | median 19.1, mean 18.1, p95 23.4, max 23.4 ms |
| hitches > 2x median | n/a (2-s averages only) | 0 of 18 | 0 of 9 |
| GPU busy | 4.24 ms/frame | | |
| present call | 0.18 ms/frame (max 0.25-4.7 ms per window) | never blocked | never blocked |
| displayed for (120 Hz panel) | | 8.33 ms x6, 16.67 x9, 25.0 x2 | 8.33 x1, 16.67 x6, 25.0 x2 |

- With the camera still, untraced M4DX holds steady at 105-112 fps. Two stretches of the log run slower:
  t=176-184 s (40-90 fps, one 31 ms fence wait) and t=214-222 s, which is the recording itself.
- **Pacing is uneven.** At 9.1 ms per frame the game is just slower than the 8.33 ms vsync, so frames stay on screen
  for one or two vsyncs in turn (8.33/16.67 ms). Under the trace both backends show 1-, 2- and 3-vsync frames.
- **No present or drawable waits.** `ca-client-buffer-wait-interval` is empty for both backends. No context switch
  inside M4DX's `swapchain_present` is a Blocked one, and `nextDrawable` only shows up preempted (Runnable). The
  game calls Present from whichever job worker runs that job: M4DX presents from Workers 1-16. D3DMetal's
  drawable present comes from the game's main thread.
- **Where waits happen.** Frame-to-frame waits are on Windows events. The game calls `SetEventOnCompletion` about
  3.1 times per frame, then `WaitForSingleObject`. Unix-side GPU fence waits total only 0.40 ms per frame untraced
  (3.1 waits). So the GPU is not what the CPU waits on. Section 2 covers how the event gets set.

**Verdict:** M4DX is CPU- or latency-bound on the M5 Max. The GPU is busy 4.24 ms of each 9.11 ms frame, present
never waits, and the frame rate is below 120 Hz.

## 2. Is M4DX CPU-bound, and on which thread?

No single thread is saturated. In the traced window the game's main thread runs 48 % of the time and each of the
16 job workers 37-42 %. The frame is set by HZD's job graph, a chain of short jobs on the workers and the main
thread that hand off through Windows events. Each hand-off costs a wineserver round trip (see 4.1). Present and
command-list Close move between workers.

Per traced frame (14.1 ms), CPU time by thread group (thread-state Running) and by code (time-profile samples,
1 sample = 1 ms):

| | M4DX ms/frame | D3DMetal ms/frame |
|---|---|---|
| all threads | 109.2 | 114.7 |
| 16 game workers | 87.8 | 88.9 |
| game main thread | 6.8 | 8.5 |
| layer/driver threads (dispatch queues, D3DMetal encoders) | 12.8 | 16.2 |
| M4DX fence-waiter threads (created per wait) | 1.5 | 0 |
| — PE code (game + d3d12.dll + Wine PE), not separable | 82.6 | 90.7 |
| — Wine unix side (ntdll.so: syscalls, server calls) | 11.4 | 14.1 |
| — layer unix side, own code | 2.9 (m4dxbridge) | 0.9 (D3DMetal) |
| — layer → Metal/AGX driver | 7.1 | 6.0 |
| — M4DX_STATS timers (`Instant::now`) | 2.6 | 0 |
| — Metal driver on dispatch threads (kernel submit, completion, FramePacing) | 4.0 | 2.8 |

The workers' ~88 ms of CPU per frame is the same on both backends, so it belongs to the game: its job system
spins before sleeping.

**Main thread per traced frame (M4DX 14.1 ms / D3DMetal 18.1 ms):**

| | M4DX | D3DMetal |
|---|---|---|
| running | 6.8 ms (PE/game 4.8, Wine unix 2.1) | 8.5 ms |
| blocked in `NtWaitForSingleObject` | 3.41 ms, 53 waits | 5.21 ms, 72 waits |
| blocked in other wineserver calls (event set/reset, messages) | 2.16 ms, 117 calls | 2.84 ms, 127 calls |
| **blocked creating fence-waiter threads (`NtResumeThread`)** | **0.51 ms, 1.2/frame** | — |
| `NtDuplicateObject` (event handle for `SetEventOnCompletion`) | 0.05 ms | ~0.10 ms in `SetEventOnCompletionAsync` |
| runnable (waiting for a core) | 0.7 ms | 0.8 ms |

**Requested breakdown for M4DX's render and submit path**, per frame, summed over the workers that run it:

| Component | ms/frame | Source |
|---|---|---|
| game code | not separable from the PE side (82.6 ms is all PE code together) | profile |
| M4DX PE side (recording, descriptor copies, root arguments, barriers) | est. < 0.5 | code reading: `append` is a vector resize plus memcpy; `CopyDescriptors*` is memmove; `ResourceBarrier` does a `QueryInterface`/`Release` per transition (~925 per frame) |
| Wine unix-call transitions | < 0.2 | ~160 unix calls per frame (57 LIST_ENCODE, 57 LIST_RELEASE, 15 submits, 22 signals, 3 fence waits, 1 present, plus `GetCompletedValue`), each a plain function call through the dispatcher |
| M4DX unix side, own code | 2.9 traced | profile: `prepare_draw`, `encode_stream`, `Allocator::encode` |
| M4DX unix side, Metal/AGX driver | 7.1 traced | profile: render-context init, `setRenderPipelineState`, `DataBufferAllocator::initializeDataBuffer`, `endEncoding` |
| M4DX_STATS timers | 2.6 traced | profile: 21 % of all m4dxbridge samples |
| encode total, untraced | 11.25 incl. timers | M4DX_STATS: 57 lists, 223 encoders (146 render), 1,576 draws, 4,811 root tables, 925 barriers, 16 commits per frame |
| submit (ECL) | 0.59 untraced, 15 calls | M4DX_STATS |
| present | 0.18 untraced | M4DX_STATS |
| kernel submit and completion (dispatch threads) | 4.0 traced | profile: `IOGPUCommandQueueSubmitCommandBuffers` → `io_connect_method`, FramePacing |
| waiting | main thread 6.1 traced (above); workers ~50 % blocked in `NtWaitForSingleObject` | thread states |

**Live encoding costs about 3-4 times the replay.** In the replay (research/cpu_profile_hzd.md, single thread),
encoding takes ~2.6 ms per frame. Live it takes ~8.6 ms without the timers, or ~10 ms on-CPU under the trace. Per
operation: indexed draw 2.9 µs live, against ~1.1-1.5 µs in the replay; render-encoder open 11.6 µs, against
4.5 µs. Encoding runs inside `CommandList::Close` on the game's workers, up to 16 at once, next to the game's
spinning jobs. The driver side shows contention: Blocked switches inside `AGX::Mempool` and `AGX::Device`
during encoding. So replay CPU gains carry over to live at least one to one, and probably more.

## 3. D3DMetal's thread picture

- **Threads doing work.** The 16 game workers are each 28-33 % busy (D3DMetal) against 37-42 % under M4DX. The
  main thread is 47 % busy. In addition, **four D3DMetal encoder/submit threads** (dispatch worker threads that run
  blocks from `D3DMCommandQueue::ExecuteCommandLists`: `CreateRenderCommandEncoder`, `SetRenderPSO`,
  `EncodeDraw*`, `Commit`) do 3.6, 3.4, 3.2 and 2.0 ms per frame, plus 1.2 ms on a fifth thread. That is about
  13.4 ms of encoding per frame off the game's threads.
- **Fence events.** A persistent `D3DMetalWineThread` runs the `SetEventOnCompletionAsync` blocks. No thread is
  created per wait (0 threads ended in the window, against 60 for M4DX).
- **API.** D3DMetal uses classic `MTLCommandQueue`/`MTLCommandBuffer` (`IOGPUMetalCommandQueue`,
  `AGXG17XFamilyCommandBuffer`), not Metal 4.
- **Critical thread.** The main thread runs 8.5 ms in an 18.1 ms traced frame. The busiest D3DMetal thread runs
  about 3.6 ms per frame. At game-workers-only granularity, D3DMetal uses about as much CPU per frame as M4DX
  (114.7 against 109.2 ms), and its encoding happens after `ExecuteCommandLists` instead of inside `Close`.

## 4. Ranked CPU paths and what to change

Estimated saving per frame. "Main" means time on the game main thread, which runs at about 50 % and sits on the
frame's dependency chain. "CPU" means total CPU spread across threads.

1. **Wine synchronisation through wineserver (harness problem, both backends): ~1,000+ wineserver round trips per
   frame.** Thread states show 76,000 wake-ups per second performed by `wineserver` for M4DX (20,927 in 275 ms) and
   73,000 per second for D3DMetal. The main thread spends 5.6 ms of each traced frame blocked in waits and server
   calls. Cause: `tools/run-in-bottle.sh` runs `wineloader` directly and skips the bottle's `[EnvironmentVariables]`,
   which set `"WINEMSYNC" = "1"` (m4dx-hzd/cxbottle.conf; CrossOver's ntdll.so has msync). The live harness
   therefore runs without msync, unlike a normal CrossOver launch, and every event set or wait goes through the
   server. **Change:** export `WINEMSYNC=1` (or the bottle's whole environment block) in run-in-bottle.sh, and
   restart wineserver so the server and the clients agree (ntdll refuses a mismatch). Expected gain: large for
   both backends. This makes live numbers realistic but is not an M4DX code change. Re-baseline both backends
   after it.
2. **M4DX unix-side encoding at Close: ~11 ms CPU per frame untraced (driver 57 %, own code 23 %, timers 21 % of
   samples).**
   - (a) **Don't time every op in live runs.** `M4DX_STATS` per-op `Instant::now` costs ~2.6 ms CPU per frame
     (about 150 ns a call under Rosetta, ~17,000 calls per frame) and skews the live profile. Keep the cheap
     counters always on, and turn per-op timing on separately (e.g. `M4DX_STATS=ops`) or sample it on 1 list in N.
   - (b) **Fewer encoders.** Render-encoder open/end and per-encoder driver data buffers are the largest driver
     items (`(render_open)` alone is 1.69 ms per frame live, 146 opens). This is the pass-merging lever already
     ranked first in cpu_profile_hzd.md. Live gains are about 2.5 times the replay's.
   - (c) **Experiment: take encoding off the game's workers**, like D3DMetal's four encoder threads. Either
     `M4DX_ENCODE_AT_SUBMIT=1` (existing flag), or a small pool that encodes after Close. Workers are only
     40 % busy, so the gain depends on whether Close sits on HZD's critical chain. Measure live, A/B, after
     change 1.
3. **One new Windows thread per `SetEventOnCompletion`: main ~0.5-0.6 ms, CPU ~1.5-2 ms, plus event latency.**
   `Fence::SetEventOnCompletion` (src/d3d12/d3d12_main.cpp) calls `DuplicateHandle` and `CreateThread` for each
   wait, ~3.1 times per frame. In the window, 60 such threads were created and ended in 275 ms. Each runs 0.49 ms
   (median) of thread start-up and teardown (Wine thread init, `NtQueryInformationThread`, `NtTerminateThread`
   server calls) and lives 1.57 ms (median, p90 4.0 ms) before it sets the event. The creating thread (the main
   thread for 25 of the 60, workers for the rest) blocks 0.51 ms per frame in `NtResumeThread`. **Change:** one persistent waiter
   thread per device (D3DMetal's model). It blocks in a single unix call on a queue of (fence, value, event)
   entries, woken by new entries or by GPU progress. It removes thread creation and probably ~1 ms of
   event-to-wake latency.
4. **Kernel submission and completion on dispatch threads: 4.0 ms CPU per frame traced** (D3DMetal 2.8 ms), mostly
   `IOGPUCommandQueueSubmitCommandBuffers` → `io_connect_method`, for 16 commits per frame (15 ECL plus present).
   cpu_profile_hzd.md already found that the per-commit signal and feedback handler cost little. The remaining
   lever is fewer commits per frame, which is bounded by HZD's 15 `ExecuteCommandLists` calls. Low priority.
5. **PE side and unix-call transitions: < ~0.7 ms CPU per frame together (estimated).** Recording is an append
   into a `std::vector`, and about 160 unix calls per frame are cheap. One small, safe item: `ResourceBarrier`
   calls `unix_handle_of` → `QueryInterface`/`Release` (two atomics plus a GUID compare) for each of ~925
   transitions per frame. A direct `static_cast` when the resource is one of ours would save on the order of
   0.05-0.1 ms of worker CPU. Not worth a PR on its own.
6. **Present: 0.18 ms per frame and never blocked.** Nothing to gain on the CPU side. Even pacing needs frames
   under 8.33 ms, or a deliberate 60 Hz cap. That is not a CPU-path change.

Order to act in: fix the harness's msync (1) and re-measure, because it changes every live number. Then (3), which
is small, local and M4DX-only. Then (2a) to make live profiles honest, then (2b)/(2c), the largest M4DX-owned CPU.

## Reproducing

Scripts (python3 -I, stdlib only) are in the scratchpad: `$S/live/analysis-cpu/scripts/` (`tp.py` parses
`xctrace export` XML with id/ref resolution; `summary.py`, `threads.py`, `mainsites.py`, `wakers.py`,
`waiters.py`, `classify.py`, `stats.py`). Raw exports are in `$S/live/analysis-cpu/raw/`. Text results are
`summary.txt`, `m4dx-threads.txt`, `d3dmetal-threads.txt`, `m4dx-waiters.txt` and `m4dx-stats-steady.txt`. For a
full 10-s window next time, record a narrower template (Time Profiler plus Thread States, without context-switch
backtraces), or several 1-2 s recordings.
