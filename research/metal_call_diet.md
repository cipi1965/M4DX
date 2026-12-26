<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Metal call diet: what the queue thread calls per frame, and what it needn't (2026-12-06)

Goal: less CPU on the queue/encode threads for the CPU-bound M2 Pro (live, M4DX ~30 fps against D3DMetal's 36).
Every number on this page: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**. Replays are `m4dx-replay` of
the HZD captures (hzd4 unless noted), `--no-images` for timing, with today's defaults (UAV_TRACK, LIST_CARRY,
PRODUCER_NARROW, QUEUE_THREADS=2) plus the likely next defaults `M4DX_RR_NARROW=1 M4DX_TS_MODE=cpu
M4DX_PRESENT_ASYNC=1`. The replay is an x86_64 Mach-O (`file`: "Mach-O 64-bit executable x86_64"; the Time
Profiler export lists it as `arch="x86_64"`), so the unix side and Metal/AGX run under Rosetta exactly as in the
game.

**Note on `M4DX_TS_MODE=cpu`:** with the default `M4DX_QUEUE_THREADS=2` it is ignored (one log line: "M4DX_TS_MODE=cpu
needs lists encoded in queue order ..."; timestamps.rs `cpu_mode`). The replay still made 660 `resolveCounterHeap`
calls in 55 frames (12/frame) with it set. So the "likely next defaults" set only turns TS_MODE=cpu on together
with `M4DX_QUEUE_THREADS=1`.

## 1. Tools

- **`M4DX_STATS_CALLS=1`** (next to `M4DX_STATS`, new, `src/unix/src/calls.rs`): a census of the Metal calls the
  encoder makes, by kind, in each stats report (`| mtl_calls ...`). `*_same` counts the calls that set what was
  already set: render state on the same render encoder, argument-table slots holding that value, the table bound
  again to an encoder that has it, root arguments uploaded with the previous upload's bytes in the same command
  buffer, the compute pipeline the compute encoder has. Off, it costs one relaxed load per call site.
- **`submit_thread_cpu` / `queue_par_cpu`** (M4DX_STATS, new): on-CPU time of the queue threads' ops and of the
  helper's chunks, next to their wall time (`submit_thread`, `queue_par_chunks`), so a CPU A/B isn't blurred by
  preemption on a busy machine. Read with `thread_info(THREAD_EXTENDED_INFO)`: **under Rosetta,
  `clock_gettime(CLOCK_THREAD_CPUTIME_ID)` returns 24 MHz ticks labelled as nanoseconds** (a 62 ms busy loop reads
  1.5 ms; ×41.7 = 125/3, the timebase), so it can't be used in the x86_64 unix side.
- **`bench/drawstatebench.m`**: CPU ns per draw of the calls `prepare_draw` makes, re-sent every draw (main) against
  left out when unchanged, by group, x86_64 (Rosetta) and arm64.
- Time Profiler traces of the replay (4 runs, line-tables build, scripts in the scratchpad; no exports in git).
  Section 3 attributes them.

## 2. Census (hzd4, frames 5-59, per frame)

From `M4DX_STATS_CALLS=1` and the existing M4DX_STATS counters. hzd4 has 1,557 draws (1,322 indexed) and 167
dispatches per frame.

| Kind | calls/frame | already set (redundant) | needed |
|---|---|---|---|
| setRenderPipelineState | 1,557 | 813 (52 %) | 744 |
| setDepthStencilState | 1,361 | 1,257 (92 %) | 104 |
| cull + winding + fill + depth clip (4 calls) | 6,228 | 4,469 (72 %) | 1,759 |
| setDepthBias | 1,557 | 1,295 (83 %) | 262 |
| setBlendColor | 1,557 | 1,313 (84 %) | 244 |
| setStencilReference | 1,557 | 1,241 (80 %) | 316 |
| setViewports | 1,557 | 1,313 (84 %) | 244 |
| setScissorRects | 1,557 | 1,311 (84 %) | 246 |
| blend/stencil/bias set at their record (pass open) | 314 | (all repeated by the next draw) | |
| **render state, total** | **17,245** | **13,012 (75 %)** | ~3,900 |
| table: descriptor + sampler heap (slots 0, 1) | 3,448 | 3,438 (99.7 %) | 10 |
| table: vertex buffers (with stride) | 3,753 | 2,008 (53 %) | 1,745 |
| table: root arguments (slots 2, 3) | 3,281 | 0 | 3,281 |
| root-argument uploads (alloc + memcpy) | 1,724 | 0 with the same bytes | 1,724 |
| setArgumentTable, render | 1,557 | 1,313 (84 %; bound to that encoder already) | 244 |
| setArgumentTable, compute | 167 | 133 (80 %) | 34 |
| setComputePipelineState | 167 | 94 (56 %) | 73 |
| **argument table + compute, total** | **12,373** | **6,986 (56 %)** | ~5,400 |
| draw calls / dispatches | 1,557 / 167 | | |
| encoders (render passes) | 324 (243) | | |
| barriers (queue + encoder) | 736 | | |
| commits | 28 | | |
| timestamp writes | 15 | | |
| residency add / remove / commit | 0 / 0 / 0 in steady state | | |
| labels, debug groups, signposts | 0 (none in the code) | | |

- **Per draw: ~19.5 Metal calls, of which ~12.5 set what is already set** (8.4 render state, 2.0 heap slots, 1.3
  VB slots, 0.8 table binds). About 7 are needed (2.5 render state, 1.1 VB slots, 2 root slots, 0.16 binds, the draw).
- **Root arguments change on every draw** (HZD writes a per-draw root CBV/table): no upload is ever reusable, so
  only the heap and VB slots and the binds are redundant on the table side.
- **Residency:** no commits in steady state without images. Image runs show 2 per frame (0.13 ms each), but those
  come from the replayer's own frame readbacks (`Device::debug_read_region` adds and removes a buffer per frame), not
  from encoding. Upload-ring chunks are created only in the first frames.
- **Labels/debug:** none exist on the encode path.

## 3. Where the encode threads' CPU goes (Time Profiler, hzd4)

4 traces, `m4dx-submit` + `m4dx-chunk-*` threads, last 2.3 s of each run (the 60-frame window), 1,269 samples
(1 ms each), main 60fcbec. Entry point = the first non-M4DX frame below our code.

| Entry point | share |
|---|---|
| unsymbolized code below our calls (objc_msgSend, libsystem, Rosetta runtime) | 34.4 % |
| `renderCommandEncoderWithDescriptor:` | **21.7 %** (~5 µs per pass, 243 passes/frame) |
| `drawIndexedPrimitives` + `drawPrimitives` | 15.3 % (where AGX emits the dirty state) |
| `computeCommandEncoder` + compute `endEncoding` | 4.8 % |
| render `endEncoding` | 3.2 % |
| `setRenderPipelineState:` | 3.2 % |
| timestamps (`writeTimestampIntoHeap`, `resolveCounterHeap`) | 2.6 % |
| commit, signal, begin/end command buffer | 3.2 % |
| copies, dispatch | 4.6 % |
| Residency commit (window start only) | 1.3 % |

Inside our own code, by stack: **M4DX_RR_NARROW's per-draw resource resolve is 6.9 %** of the encode threads
(`uavres::resolve`: a new `Vec` grown on every draw 3.9 %, the registry's `buffer_at` BTreeMap lookups 2.4 %, the
view-ID `HashMap` 0.6 %), M4DX_STATS's own `barrier_kind` map 1.2 % (stats runs only).

## 4. What a redundant call costs (bench/drawstatebench.m)

2,000 draws in one render encoder, root address changing every draw (as on HZD), median ns per draw of 30 reps,
two runs agree within 3 %:

| re-sent every draw | x86_64 (Rosetta) | arm64 |
|---|---|---|
| everything (main) | 242-248 | 143 |
| nothing (only what changed) | 130-134 | 78 |
| only PSO + DSS | 143-153 | 85 |
| only cull/winding/fill/clip/bias/blend/stencil | 173-175 | 104 |
| only viewport + scissor | 160-167 | 100 |
| only heap slots | 139 | 74 |
| only VB slots | 140 | 78 |
| only the table bind | 136 | 74 |
| render state left out, table as main | 153-154 | 80 |
| table left out, render state as main | 219-220 | 120 |

A redundant set is not free: AGX marks state dirty and re-emits it at the next draw. Leaving out the redundant
**render state saves ~90-95 ns per draw** under Rosetta (~0.14 ms/frame at HZD's 1,557 draws); leaving out the
redundant **table writes and binds saves ~20-28 ns per draw** (~0.04 ms/frame). Rosetta costs 1.7-1.8× here.
The root address changing on every draw costs ~100 ns per draw by itself ("nothing" 130 ns against 35 ns for a draw
with no table change at all), and on HZD it can't be avoided.

## 5. Changes

Since 2026-12-25 `M4DX_STATE_DIET` is on by default, and so is the argument-table part of item 1, as `M4DX_TABLE_DIET`
(`=0` turns either off); `M4DX_BIND_DIET=1` keeps the rest of item 1. Numbers: section 10.

1. **`M4DX_BIND_DIET=1` (opt-in, queue.rs):** `Encoder` mirrors what its argument table holds (`tab`, every write
   goes through `tset`/`tset_stride_diet`; QueryOps' write to slot 0 marks it unknown), and with the flag skips
   writes of the value a slot holds (heaps, VBs, root), binding the table to an encoder that has it (Metal reads the
   table's contents at each draw and dispatch, so one bind per encoder sees every later write), re-uploading root
   arguments whose bytes equal the previous upload in the same command buffer (never on HZD), and
   `setComputePipelineState` of the pipeline the compute encoder has (the pipeline is held so its address can't be
   reused). Off, the command stream is unchanged (the mirror is updated, nothing skipped).
2. **RR_NARROW resolve without a per-draw allocation:** `Sync::draw` passes a buffer kept in `Sync` (`rr_keys`)
   to the resolve instead of returning a new `Vec`. Identical command stream; always on.
3. Census and CPU-time stats (section 1).

4. **`M4DX_STATE_DIET=1` (opt-in, follow-up PR; supersedes #129, whose diff predates render-pass carry):** render
   state the open render encoder already has is not set again. `RenderShadow` (reset at begin_render and
   adopt_carry) records PSO, depth-stencil, cull/winding/fill, depth bias, depth clip, blend colour, stencil
   reference, viewports and scissors; the blend/stencil/bias records set while a pass is open update it; the last
   pipeline is held so a PSO or depth-stencil address can't come back as another's. Off, prepare_draw makes the same
   calls in the same order as before. Its A/B is section 6, arm D (measured on the experiment branch with the same
   logic).

Not done here:
- Render-encoder opens (21.7 % of the encode threads) are the biggest single cost, but only fewer passes reduce them
  (pass merging; research/pass_merge.md). Descriptor reuse saves only our setup (research/cpu_profile_hzd.md).
- RR_NARROW's `buffer_at` lookups (2.4 %): caching resolves per (pipeline, root data) would need invalidation on
  heap/descriptor writes; left for when RR_NARROW becomes the default.

## 6. A/B (hzd4 replay)

Arms: **A** main 60fcbec + the CPU-time stats only (worktree `diet-base`); **B** this branch, no flag (RR_NARROW
resolve without allocation; the table mirror kept but nothing skipped); **C** this branch + `M4DX_BIND_DIET=1`;
**D** branch `metal-call-diet-state` + `M4DX_BIND_DIET=1 M4DX_STATE_DIET=1` (render state left out too). Order
A B C D D C B A per round, `--no-images`, `M4DX_STATS=1 M4DX_STATS_GPUFREQ=1`, all with
`M4DX_RR_NARROW=1 M4DX_TS_MODE=cpu M4DX_PRESENT_ASYNC=1`. Metric: on-CPU ms per frame of the encode threads
(`submit_thread_cpu + queue_par_cpu`, frames 5-59) and GPU busy (frames.csv median); per round, each arm's two runs
against A's two runs of the same round, then the median of those ratios. Rounds with a vkd3d run active dropped;
GPU busy only from run pairs whose clocks are within 10 %.

**`M4DX_QUEUE_THREADS=1`** (one encode thread, deterministic work; also the only setting in which `M4DX_TS_MODE=cpu`
is on), 22 rounds, all at 1,600 MHz:

| arm | encode CPU ms/frame (median of arm) | vs A, median of per-round ratios [range] | GPU busy ms | vs A |
|---|---|---|---|---|
| A main | 3.003 | | 4.704 | |
| B no flag | 2.973 | −0.5 % [−6.5..+6.7] | 4.703 | −0.1 % |
| C `M4DX_BIND_DIET=1` | 2.980 | −0.7 % [−5.2..+9.5] | 4.703 | −0.0 % |
| D + `M4DX_STATE_DIET=1` (experiment) | 2.934 | **−2.4 %** [−7.8..+14.2] | 4.639 | **−1.4 %** [−2.9..+2.1] |

In the first 12 of those rounds D was −3.5 % CPU and −1.3 % GPU busy in every round (−2.9..−1.0 %).

**Default `M4DX_QUEUE_THREADS=2`** (the queue thread plus a speculating helper), 20 rounds kept of 22, machine load
average 4-24 from other sessions (GPU clocks 830-1,620 MHz): A 4.32 ms/frame (3.21 queue thread + helper), B +0.2 %,
C +2.8 %, D +1.1 %, each with a per-round spread of ±10-20 %. Nothing is resolvable at that noise; the QT=1 rounds
are the measurement.

Reading: the RR_NARROW allocation and the table diet are each within ±1 % (expected from the bench: ~0.04 ms/frame for
the table side). The render state is the part that pays, on the CPU (~0.07-0.1 ms/frame here, in line with the
bench's 90-95 ns × 1,557 draws) and on the GPU: AGX re-emits state it was told to set, and that costs GPU time too.
Note also that QT=1 + TS_MODE=cpu encodes with 2.9-3.0 ms of CPU per frame against 4.3 ms for QT=2's two threads
(the helper's chunks and re-encoded speculation misses), and GPU busy 4.70 against 5.21-5.28 ms.

## 7. Validation

- Images (hzd4, 60 frames, against main 60fcbec): main vs main again worst 0.0053 % of pixels changed; this branch
  with `M4DX_BIND_DIET=1` worst 0.0041 %; the state experiment worst 0.0079 %. All within the replay's noise.
- No "fence value never reached", validation errors or GPU faults in any replay log.
- tools/run-tests.sh (bottle m4dx-test-a1): 42/42 PASS with `M4DX_BIND_DIET=1` and without.
- Full Mac vkd3d with `M4DX_BIND_DIET=1`: **563/599** pass, 507 of the 529 natively-passing, against 561 for the
  baseline (`pm/m166-off.csv`). The only differences are the known flakes: test_sdk_configuration_creation and
  test_sdk_configuration_set_sdk_path timeout -> pass, test_root_signature_embedded crash -> timeout.

## 8. Census on hzd3 (same build, per frame of 55)

1,672 draws (1,467 indexed), 176 dispatches. Already set: PSO 55 %, DSS 95 %, raster 73 %, depth bias 84 %, blend
85 %, stencil 83 %, viewports 85 %, scissors 85 %; heap slots 99.7 %, VB slots 56 %, root slots 0 %; table binds
85 % (render) / 81 % (compute); compute PSO 58 %. Same picture as hzd4.

## 9. Ranked list

1. **Redundant render state** (#129's ground): 13,000 calls/frame, −2.4/−3.5 % encode CPU and −1.4 % GPU busy on
   the replay (QT=1). Rebase #129 or take `metal-call-diet-state`; needs the M2 Pro A/B and an HZD popcheck.
2. **Render-encoder opens**: 21.7 % of the encode threads (~5 µs per pass). Only fewer passes help.
3. **QT=2's helper**: on the replay its speculation costs ~1.3 ms/frame of extra CPU over QT=1, and it keeps
   TS_MODE=cpu off. Worth a live look at whether the parallelism still pays once encoding is cheaper.
4. **RR_NARROW's resolve** (`buffer_at`, 2.4 %), if RR_NARROW becomes the default.
5. **Argument-table diet** (`M4DX_BIND_DIET`): ~5,400 calls/frame fewer, within noise (−0.2 % beyond B). Keep opt-in.

## 10. On by default (2026-12-25, M2 Pro 16-core GPU, macOS 27.2.1)

Recorded frames, encoded without GPU work (x86_64 under Rosetta, one encoding thread). Submit thread per frame against main 6aa486a,
95 % intervals, 4 runs per arm in the megabase and 3 in the others. The replayer's own stand-in command buffers are left out.

| capture | instructions | cycles |
|---|---|---|
| Satisfactory, large save ("megabase") | 61.3 -> 44.5 M, -27.4 % +-0.5 | 18.4 -> 15.4 M, -15.9 % +-10.6 |
| Artisan | 39.6 -> 29.3 M, -26.2 % +-0.3 | -15.6 % +-22.7 (not certain) |
| HZD | 35.5 -> 30.0 M, -15.4 % +-0.5 | 12.4 -> 11.4 M, -8.0 % +-3.0 |
| Hellblade | 20.7 -> 18.7 M, -9.8 % +-0.5 | -5.1 % +-5.3 (not certain) |

Megabase, instructions: render state -21.1 %; slot 3 and the command records -3.4 %; argument table -3.0 %.
Share of the megabase's calls that set what was set already: pipeline 92 %, depth-stencil 99 %, raster 97 %, scissors 98 %, heap slots 99 %,
table binds 98 %, vertex buffer slots 33 %; root arguments with the same bytes 11 %, so that part stays opt-in.
Not measured in a running game yet. Where the GPU is the limit, expect less processor time, not more fps.
