<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# `M4DX_TS_INLINE=1`: EndQuery timestamps inside encoders (2026-12-07)

research/m3vm4_copyts.md found that on the M2 Pro (Apple8) an MTL4 command-buffer-level
`writeTimestampIntoHeap` costs ~14 µs of GPU time per stamp. M4DX writes EndQuery(TIMESTAMP) that way. A stamp
written inside an encoder (`writeTimestampWithGranularity`) costs ~0.05 µs. With `M4DX_TS_MODE=cpu` the default
(no resolves), stamp placement is the last timestamp cost left. This flag moves HZD's 14 stamps per frame off
command-buffer level.

Machines:
- **M2 Pro 16-core GPU (Apple8), 32 GB, macOS 27.0.1, replay x86_64 under Rosetta**;
- **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3** (control).

Branch `fix-tsinline`, on main 98dcb4b. The flag is off by default; with it off, M4DX does what main does (only
stats counters and passlog lines are added).

## What the flag does (`src/unix/src/timestamps.rs`, `queue.rs`)

At each EndQuery(TIMESTAMP):
1. **An encoder is open** (the list's compute encoder, its render pass, or the previous list's render pass
   carried into this list): the stamp goes at the end of that encoder, after a queue barrier. The encoder then
   ends as it does without the flag. Compute uses `writeTimestampWithGranularity:Precise`; render uses
   `…afterStage:Fragment`.
2. **Nothing is open:** the stamp is deferred to the start of the next encoder of application work that this
   thread begins in the same command buffer. It is written there after a queue barrier, before the encoder's own
   barriers. The hook is queue.rs `note_encoder`, which every app encoder passes through (`Sync::app/pass/copy`,
   `full_barrier`).
3. **The command buffer ends first**, or a GPU resolve needs the slot: no work came after the EndQuery in that
   command buffer. The stamp goes into a small encoder of its own: queue barrier, a 4-byte `fillBuffer` (an empty
   encoder is dropped and its stamps are never written), then the stamp.

Each stamp's queue barrier is `barrierAfterQueueStages:All beforeStages:<the encoder's stages>` with visibility
None.

Bookkeeping (owed entries, CPU jobs, the cb-mode GPU resolve) is unchanged: the slot is still written in the same
command buffer.

Limits:
- **Metal writes at most 4 encoder-level timestamps per encoder.** Later ones stay 0, for compute and render, on
  both GPUs (below). So at most 3 stamps wait for the next encoder, which leaves room for one at its end; a 4th
  sends the waiting ones to an encoder of their own first.
- `M4DX_TS_RESOLVE=now` turns the flag off.

### Semantics vs. D3D12 and the command-buffer stamp

- D3D12 takes the timestamp once all earlier work on the queue has completed.
- The command-buffer stamp: "captures a timestamp after work prior to this command in the command buffer is
  complete" (MTL4CommandBuffer.h).
- The encoder stamps cover only the work of their own encoder:
  - compute: "ensures that any prior work finishes, but doesn't delay any subsequent work";
  - render: "only guarantees all draws prior to this command are complete".

  Measured below:
  - without a barrier, an end-of-encoder stamp comes out ~50 µs *before* the end of an earlier encoder that
    overlaps it (D3D12 work with no barrier between overlaps);
  - a start-of-encoder stamp comes out 50–300 µs early.
- With a queue barrier (after all stages) right before it, the stamp waited for all earlier work in every rep,
  on both GPUs: at the end of an encoder, at the start of the next one, in the next command buffer, in render and
  in compute. So every stamp here takes one, and its value has the D3D12 meaning.
- What still differs:
  - At the end of an encoder the barrier delays only the stamp.
  - At the start of the next encoder it holds that encoder's work until everything before is done. For HZD
    that is the first encoder of a list, which waits for everything already.
  - Nothing waits for an encoder stamp. The command-buffer stamp holds back all later work, and on Apple8 that
    drain is its cost.
  - A render stamp at the end of a pass is taken after the fragment stage of its draws, before the store
    actions run.
- **Command-buffer and encoder stamps must not be mixed.**
  - A command-buffer stamp followed by a barrier-held encoder stamp came out in the wrong order in 200/200 reps
    on both GPUs: the command-buffer stamp reads 3–6 µs later, though it was written first.
  - In HZD replays the same mix inverted 2–6 stamp pairs in 60 frames (below).
  - So with the flag every stamp is encoder-level. Case 3 uses an encoder of its own rather than the
    command-buffer stamp, even though it costs about as much on Apple8.

## Stamps per frame by placement (hzd4, frames 5–59, M4DX_STATS)

What was open at each EndQuery (`ts_at_*`), and where the stamp was written (`ts_inline`, `ts_next`, `ts_tail`):

| | main / flag off | flag on |
|---|---|---|
| a compute encoder open (stamp after a copy/dispatch in it) | 5 | 5 → **inside it, at its end** |
| nothing open (a list that is only EndQuery + ResolveQueryData, at a call's start) | 9 | 6 → **start of the next encoder** (dispatch, UAV clear, render pass, copy) / 3 → **own encoder** (the call's command buffer holds nothing else) |
| command-buffer-level stamps | **14** | **0** |

No timestamp came with a render pass or a carried pass open. Per frame: 3 own encoders replace 3 command-buffer
stamps, and 11 stamps move to encoders that exist anyway. In the passlog, `J i|d|n|e`; at most 1 stamp waited at a
time.

## Correctness

- **Images**: hzd3 and hzd4, 60 frames each, M5 Max image runs (`compare.py`):

  | | hzd4 worst frame | hzd3 worst frame |
  |---|---|---|
  | main vs flag off | 0.0033 % changed | 0.0079 % |
  | flag off vs on | 0.0035 % | 0.0079 % |
  | main vs on | 0.0033 % | 0.0046 % |

  All within replay noise (main vs off is the noise floor).
- **Stamp order across a frame**: a diagnostic build (not committed) dumped every stamp's slot, command buffer,
  thread and CPU-resolved value. Within each queue thread, in recording order, the count of values lower than the
  one before:

  | build | hzd4 M5 Max | hzd3 M5 Max | hzd4 M2 Pro |
  |---|---|---|---|
  | flag off (all command-buffer level) | 0 / 843 | 0 / 843 | 0 / 843 |
  | prototype: open encoder only, else command-buffer level | 2 | 4 | — |
  | prototype: as final, but command-buffer stamp at the command buffer's end | 2–3 | 0 | — |
  | **final** | **0** | **0** | **0** |

  No stamp was zero or `MTLCounterErrorValue`. The values the frame's own stamps bracket are the same order of
  magnitude with the flag on and off.
- **tests/** (`tools/run-tests.sh`, bottle m4dx-test-a3): 49/49 pass with the flag off. With `M4DX_TS_INLINE=1`
  exported for the whole suite, 49/49 pass too; that includes timestamptest and tsordertest in cpu and cb
  modes. New lines in run-tests.sh: `timestamptest-inline`, `tsordertest-inline`, `tsordertest-inline-cb`.
- **vkd3d-proton** (full suite, `-j 6`, vs pm/m166-off.csv at 561), flag off and flag on: see "vkd3d" below.

## Microbenchmark: `bench/tsinlinebench.m`

Encoder A runs a ~0.3–0.6 ms ALU dispatch and ends with its own Precise stamp a1. The arms place another stamp
after A and check its order against a1 (200 reps, µs relative to a1; "bad": stamps before a1). "bad2" counts B's
start stamp coming out before the stamp between A and B.

| arm | M5 Max bad | median µs | M2 Pro bad | median µs |
|---|---|---|---|---|
| B no barrier, dispatch, stamp at its end | 200 | −51.5 | 200 | −24.1 |
| B no barrier, dispatch, **queue barrier + stamp at its end** (case 1) | 0 | +3.4 | 0 | +11.3 |
| B queue barrier at start, dispatch, stamp at end | 0 | +3.4 | 0 | +9.1 |
| B **queue barrier + stamp at its start** (case 2) | 0 | +0.4 | 0 | +0.6 |
| B no barrier, stamp at its start | 200 | −246 | 200 | −53.5 |
| B render: queue barrier + stamp afterStage:Vertex at start | 0 | +0.25 | 0 | +26.5 |
| B render: draw, queue barrier + stamp afterStage:Fragment at end | 0 | +9.5 | 0 | +33.8 |
| B in the next command buffer, queue barrier + start stamp | 0 | +0.5 | 0 | +4.0 |
| **own encoder** (barrier, 4-byte fill, stamp) between A and B (case 3), then B start stamp | 0, bad2 0 | +0.5 | 0, bad2 0 | +0.6 |
| command-buffer stamp between A and B, then B barrier + start stamp | 0, **bad2 200** | +4.9 | 0, **bad2 200** | +5.9 |
| command-buffer stamp between A and B (M4DX's EndQuery today) | 0 | +4.9 | 0 | +5.9 |

Metal API validation (`MTL_DEBUG_LAYER=1`, M5 Max): no errors.

Stamps per encoder (separate test): 8 consecutive stamps in one compute encoder write the first 4; the rest
stay 0. That holds for Precise or Relaxed, with or without work between them, on both GPUs. 4 encoders × 2 or
2 × 4 write all 8. Render: 3 at the start + 1 at the end all write; 6 + 1 write 4 + the end one. The first
vkd3d run caught this: `test_query_timestamp_write_after_read` writes 8 EndQuery in a list with no work, and
with no cap 4 stayed 0. Hence the cap of 3 waiting stamps.

## Timing: hzd4 replay A/B

`m4dx-replay <hzd4> <out> --no-images --uav-barriers`, `M4DX_STATS=1 M4DX_STATS_GPUFREQ=1`. Arms: main 98dcb4b,
this branch with the flag off, and with it on. The order rotates and reverses per round, with one gpu.lock hold
per round. GPU busy ms is the median per frame over frames 5–59. A round is dropped when its arms' clocks differ by
more than 10 %.

The timing binaries predate the cap of 3 waiting stamps. It changes nothing for HZD: at most 1 stamp ever
waits.

### M2 Pro (Apple8): 10 rounds, 10 kept, all at 1387 MHz (PERF, 99 % at max)

| arm | GPU busy ms/frame | MHz | Mcycles/frame | busy range |
|---|---|---|---|---|
| main 98dcb4b | 13.477 | 1387 | 18.69 | 13.45–13.53 |
| flag off | 13.502 | 1387 | 18.73 | 13.44–13.56 |
| **flag on** | **13.319** | 1387 | **18.47** | 13.27–13.36 |

- Per round, **on vs main: −1.11 % busy and −1.11 % Mcycles**, in a range of −1.8 to −0.7 %: every round is
  faster.
- Off vs main: +0.20 % (−0.4 to +0.6), i.e. noise.
- −0.16 ms/frame is 11 stamps × ~14 µs. That matches the per-stamp cost in m3vm4_copyts.md for the 11 stamps that
  no longer need an encoder of their own. The 3 own-encoder stamps cost about what the command-buffer stamps did.

### M5 Max (control)

18 rounds, 13 kept. Rounds 4, 5, 8, 9 and 14 were dropped for a clock spread over 10 %. No vkd3d or other replay
ran during any round.

| arm | GPU busy ms/frame | MHz | Mcycles/frame | busy range |
|---|---|---|---|---|
| main 98dcb4b | 4.729 | 1610 | 7.61 | 4.62–4.87 |
| flag off | 4.705 | 1609 | 7.50 | 4.60–4.93 |
| flag on | 4.639 | 1606 | 7.44 | 4.58–5.19 |

- Per round, on vs main: −0.89 % busy and −0.27 % Mcycles (ranges −5.9 to +10.7 % and −7.1 to +13.2 %).
- Off vs main: −0.09 % / +0.10 %.
- Neutral within noise, as expected: on the M5 Max a command-buffer stamp costs 0.07–0.39 µs.

## vkd3d

Full suite, `-j 6`, bottle m4dx-test-a3, M5 Max. Baseline pm/m166-off.csv: 561.

| run | pass | vs baseline |
|---|---|---|
| flag off | 563 / 599 | only the known flakes (`sdk_configuration_creation`, `sdk_configuration_set_sdk_path` pass; `root_signature_embedded` crash → timeout) |
| flag on, before the 3-stamp cap | 562 | + `test_query_timestamp_write_after_read` fails (8 EndQuery with no work: 4 of them stayed 0) |
| **flag on, final** | **563 / 599** | the same per-test results as flag off |

## With `M4DX_ENC_FOLD=1` (#268, rebased on main 19c2374)

With ENC_FOLD, a call's first list takes over the ExecuteCommandLists barrier encoder as its open compute
encoder. HZD's list-start timestamps therefore find a compute encoder open. That encoder has no work yet: these
are the lists that hold only EndQuery + ResolveQueryData.

Ending it for the stamp would bring back the boundary ENC_FOLD removes. So in that encoder the stamp goes in
with the encoder kept open (`J k`, `ts_kept`):
- queue barrier, a 4-byte fill (so the encoder isn't dropped as empty), then the stamp;
- the list's first dispatch, copy or UAV clear, if any, still continues the encoder;
- this happens once per encoder; a second stamp ends it as usual.

Work folded into an open encoder doesn't count as a new encoder for deferred stamps. That can't matter: stamps
are only deferred when no encoder is open.

hzd4 on the M5 Max, passlog over 60 frames, ENC_FOLD=1 + TS_INLINE=1, per frame:

| placement | per frame |
|---|---|
| kept in the open ExecuteCommandLists encoder | 5.2 |
| at the end of an open compute encoder | 5.0 |
| at the start of the next encoder | 0.8 |
| own encoder | 3.0 |
| command-buffer level | 0 |

Checks:
- Compute encoders: ENC_FOLD alone 204 over the first stats window, with TS_INLINE 205.
- Images, worst frame (0.0054 % is the noise between no flags and ENC_FOLD):

  | pair | worst frame |
  |---|---|
  | no flags vs ENC_FOLD | 0.0054 % |
  | ENC_FOLD vs ENC_FOLD + TS_INLINE | 0.0049 % |
  | no flags vs both | 0.0023 % |

- Stamp-order dump: 0 inversions of 843 stamps, none zero.
- After the rebase on 19c2374:
  - run-tests passed 52/52 with TS_INLINE off and on;
  - full vkd3d with TS_INLINE on passed 563/599, with the same per-test results as flag off (bottle m4dx-test-a3).
- After the rebase on fc51b5e (#270 tools, #271's one-line clear_uav_staged fix; no conflicts): rebuilt, and
  run-tests passed 52/52 with TS_INLINE off and on.

## What's left

- The 3 own-encoder stamps per frame still cost about as much as the command-buffer stamps did on Apple8. They
  are lists that hold only EndQuery + ResolveQueryData, and their call's command buffer holds nothing else. Moving
  them into the previous or next call's command buffer would change which commit (and so which fence value) the
  owed entry belongs to. It isn't done.
- With the flag, stamps in a compute encoder still end it, as without the flag. Keeping the encoder open after the
  stamp would save an encoder boundary (10–20 µs on Apple8, m3vm4_pass.md), but that is the pass work's topic.
- Not tried live in HZD (replay only). Before a default flip: a live M2 Pro run and an HZD popcheck, and a look at
  HZD's own GPU-time overlay or its DRS, which read these values.
