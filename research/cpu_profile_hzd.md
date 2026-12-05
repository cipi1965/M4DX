<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Where the unix side's CPU time goes (HZD replay, 2026-12-05)

Machine: M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3. Capture `hzd3` (60 frames of HZD gameplay, wire v27),
replayed with `m4dx-replay --no-images` (x86_64 under Rosetta, like the live unix side). Main at 0780e80 / b088ec1.

## Measuring

The replay's `cpu_ms` is frame wall time (~12-13 ms): it includes the replayer reading the capture and patching
streams (~1.5 ms/frame) and waits for the GPU (span ~12 ms vs ~7 ms busy). frames.csv now also has `bridge_ms`
(time inside unix calls, pipeline creation and fence waits excluded) and `encode_ms` (LIST_ENCODE alone), and
summary.json has `window_calls` (calls and ms per call id). With `M4DX_STATS=1` the replayer flushes the stats report
at window start, after frame 5 and at the end, so the last report covers the steady frames.

Per frame (medians of frames 2-59): **bridge ~2.8-5.0 ms** (2.8 ms on a quiet machine after a reboot, ~5 ms while
other replays ran), of which **encoding at Close ~90 %** (57 lists, ~233 encoders, ~1,550 draws, ~490 barriers,
15 commits per frame), submit ~0.4-0.55 ms (~36 µs per ExecuteCommandLists), everything else < 0.1 ms.

## Profile

Time Profiler on the replay (symbolicated with a `debug = "line-tables-only"` build) and `M4DX_STATS` per-op times,
frames 5-59 (the per-op times include the stats overhead; the absolute numbers are from the busy machine, ~5 ms bridge):

| Cost | ms/frame | Notes |
|---|---|---|
| Opening render encoders | ~1.0 | 145/frame, ~7 µs each, almost all in `renderCommandEncoderWithDescriptor` (AGX) |
| Ending encoders | ~0.3 | |
| Metal draw calls themselves | ~0.95 | ~0.6 µs each, incl. the driver's state emission |
| Render state per draw | ~0.57 | pipeline, depth-stencil, raster, viewports, scissors (#129) |
| Binding per draw | ~0.24 | vertex buffers, root-argument upload, table addresses, table bind |
| Timestamp queries | ~0.3 | 14/frame, ~22 µs each (`writeTimestampIntoHeap`) |
| Dispatches | ~0.29 | 141/frame, incl. compute encoder opens |
| ClearRenderTargetView | ~0.24 | 21/frame, 11 µs each (ends and reopens the pass) |
| CopyTextureRegion | ~0.2 | 12.5/frame, 16 µs each |
| SetGraphicsRootDescriptorTable | ~0.2 | ~4,700/frame, 43 ns each |
| SetPipelineState | ~0.17 | |
| Barriers | ~0.17 | |

**About 85 % of encoding time is inside Apple's Metal/AGX driver**; our own Rust code (stream parsing, handle lookups,
allocations, locks) is a small share, with no hashing or lock hot spot. The driver allocating command-buffer memory
(`IOGPUResourceCreate`) shows up only in the first frames of a replay, while the freshly created MTL4 allocators warm
up; it is a replay artefact, not a steady-state cost.

Ranked by estimated saving:
1. Fewer render encoders (about 100 passes per frame end at SetRenderTargets, plus clears): up to ~1 ms of CPU, plus
   GPU time. Pass merging work.
2. Redundant render state (#129): ~0.3-0.5 ms.
3. Timestamp writes (#152/#163): ~0.3 ms.
4. Submit: ~0.4-0.55 ms per frame for 15 commits.
5. Binding cache: see below, ~1 %.
6. Small per-op allocations in the stream loop: < 0.05 ms.

## Tried, not shipped: binding cache (~1 %)

Branch `opt-cpu-bind-cache`: reuse the root-argument upload while the data is unchanged in the same command buffer,
skip argument-table addresses that didn't change (shadow array), bind the table once per render encoder (Metal
snapshots the table at each draw), skip SetRootSignature with the same signature, no Vec per SetRootConstants.
ABBA, 8+8 runs, `--no-images` (bridge / encode / GPU busy, median of per-run medians [range]):

| | bridge ms | encode ms | GPU busy ms |
|---|---|---|---|
| main | 2.847 [2.80-3.57] | 2.592 [2.55-3.17] | 7.04 [6.97-8.15] |
| bind cache | 2.810 [2.76-2.96] | 2.563 [2.51-2.69] | 6.98 [6.89-7.04] |

`M4DX_STATS` per-op time over frames 5-59 agrees: the draws' binding step (`(draw_bind)`) went from 10.4 to 9.8 ms
in total, ~0.01 ms per frame; SetRootSignature and the root-table records didn't change measurably.
Images identical within the replay's usual noise (worst 0.004-0.006 % of pixels). −1.3 % unix-side CPU and −0.9 %
GPU, inside the noise: not worth a cache whose bugs (stale bindings) would be silent. A first version of it had a
wrapper that never reached `setAddress` (a blanket rename made it call itself), so the table kept stale or zero
addresses and the GPU hung: any such cache needs a debug check that every slot a shader reads is set.

## Encoder opens, submits, residency, waits (2026-12-05, `cpu2`)

Machine: M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3. hzd3 replay, `--no-images`, main 239422e (after #187/#188)
unless noted. Microbenchmark: `bench/cpubench.m` (x86_64 under Rosetta like the unix side, and arm64 for comparison).

**Render-encoder open.** `M4DX_STATS` with a temporary timer around all of `begin_render` (frames 5-59, ec14120):
4.5 µs per pass, of which `renderCommandEncoderWithDescriptor` is 3.8 µs, `Sync::pass` 0.15 µs and our descriptor
setup (MTL4RenderPassDescriptor, attachments, size) ~0.5 µs: ~0.07 ms/frame for ~146 passes. In the microbenchmark the
driver call costs 1.9-3.2 µs (x86_64; 1.2-2.1 µs native arm64), growing with the attachment count (1 colour 2.1 µs,
4 colours + depth/stencil 3.2 µs). Load vs DontCare and a visibility buffer change nothing; reusing one descriptor
object saves only our setup (0.2-0.7 µs), not the driver's time. In the profile the driver time is
`initWithCommandBuffer:...` (render context and framebuffer setup, `MTL4RenderPassDescriptor validate`, end-of-tile
program lookups) and command-buffer storage (`IOGPUMetalCommandBufferStorageAllocResourceAtIndex`). Allocators keep
their memory across Reset (`allocatedSize` unchanged), so that storage cost should not grow in steady state.
Conclusion: a descriptor cache could save at most ~0.05 ms/frame (~1.5 % of bridge), the size of the binding cache
that was not shipped. Fewer passes is the only real lever.

**Submit** (temporary timers, frames 5-59, ec14120, before #187): 16.5 µs per ExecuteCommandLists, 15 per frame
(~0.25 ms/frame): the ECL barrier command buffer 6.7 µs (2.9 of it `begin`: allocator reset, new command buffer;
#187 now skips it when the queue is idle), the commit call 7.1 µs for ~4.8 command buffers (the driver merges render
encoders at commit: `mergeRenderEncoders:...`), residency check, signal, feedback handler and reaping together < 1 µs.
Microbenchmark: commit of one command buffer 0.38 µs, + timeline signal 0.52, + feedback handler 0.68; so the
feedback handler and the per-commit signal are not worth removing.

**Residency commits.** Replay steady state: 2 commits in 55 frames (0.1 ms each). A commit after adding or removing
one allocation costs 0.3-0.5 µs in the microbenchmark, independent of set size (10 to 10,240 allocations), and an
unchanged set 0.04 µs. The ~0.1 ms commits seen live are therefore the cost of making new memory resident, not of
the set's size; the replay can't reproduce the live rate. Possible live experiment: don't mark the set dirty on
removals (the set keeps them resident until the next add), only on adds.

**Queue waits on values already reached** (branch `opt-cpu2-wait-reached`, not shipped): skipping
`waitForEvent` when the event's `signaledValue` already reaches the value is exact (events only go up; a rewind swaps
the event). In the replay all ~6 waits per frame are already reached (it serialises calls), but the GPU waits cost
nothing measurable and the CPU side is ~2 µs each. ABBA 8+8 (median of per-run medians [range]):

| | bridge ms | encode ms | GPU busy ms | GPU span ms |
|---|---|---|---|---|
| main 239422e | 3.034 [2.90-3.27] | 2.754 [2.65-2.95] | 6.185 [6.10-6.40] | 12.200 [12.02-12.65] |
| skip reached waits | 2.992 [2.87-3.29] | 2.708 [2.62-2.97] | 6.161 [6.10-6.27] | 12.232 [11.98-12.67] |

Within noise (an earlier 8+8 on ec14120 had it 2.5 % slower), images identical within the replay's noise (worst
0.0027 %). Not worth a sync change.
