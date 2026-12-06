<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# tools/trace

`metal_trace.py` measures, per frame, the GPU busy and idle time, command buffers, encoders and overlap from an
Instruments Metal trace. It also lists every GPU idle interval with a probable cause. It needs Python 3 and its
standard library, plus `xcrun xctrace`, which comes with Xcode. All data is Metal API-level data that Instruments
records: GPU intervals per channel, the submission table, presents and the GPU performance state.

The other scripts here (`gpi2csv.py`, `gpienc.py`, `enckeys.py`, `passmap.py`) are older per-encoder tools for
hzprof-labelled traces.

## Recording

**Use the Metal System Trace template. Don't pass `--window`.**

```
pgrep -f HorizonZeroDawn.exe        # the game's pid
xcrun xctrace record --template 'Metal System Trace' --attach <pid> --time-limit 5s --no-prompt \
    --output ~/traces/m4dx-<scene>.trace
# replay (#204):
xcrun xctrace record --template 'Metal System Trace' --no-prompt --output main.trace \
    --launch -- <worktree>/src/unix/target/x86_64-apple-darwin/release/m4dx-replay <cap> <out> --no-images
```

- **Recording mode.** Each template has a default recording mode. `xctrace record` has no flag to change it,
  except `--window`, which switches to windowed mode.
  - Metal System Trace defaults to **Deferred**, which keeps everything (the #204 replay traces).
  - Game Performance defaults to **Windowed (5 seconds)**, which is a ring buffer. On HZD that kept only the last
    **~0.25 s** of Metal data out of a 10 s recording (#195: 18 and 9 frames).
  - `--window <t>` makes any template windowed.

  The `recording:` line in the output shows the template and mode, and the tool warns on windowed traces. If you
  need Game Performance's extra instruments, add them to the Metal System Trace with `--instrument '<name>'`. The
  other option, untested here, is to save a Deferred copy of the Game Performance template from the Instruments
  app and pass its path to `--template`.
- **Size.** A deferred trace grows by about 25 MB/s with HZD-like load (97 MB for the 3.9 s replay). Exporting
  takes 5–20 s per trace. 3–5 s, which is 100–300 frames, is plenty. Pass `--cache DIR` to keep the exported
  tables for later runs.
- **GPU performance state.** Instruments records a coarse GPU performance state (Minimum, Medium or Maximum);
  `perfstate` shows it over time and research/gpu_perfstate.md explains how it relates to the real clock.
  The `GPU perf state:` line reports `gpu-performance-state-intervals` over the analysed frames.
  - In #195, M4DX ran at Medium and D3DMetal at Minimum. Every D3DMetal pass looked 1.4–2× slower because of that.
  - The #204 replay trace changed state during the run: Maximum 47 %, Medium 29 %, Minimum 24 %.
  - To compare two runs, record them **back to back**, with the same scene, camera and settings. Check that both
    show the same state. If they don't, the milliseconds are not comparable. Re-record, or compare only counts
    and overlap ratios.
  - #195 suggests pinning the state with Xcode → Devices → Device Conditions → GPU Performance State. That hasn't
    been verified on a Mac host.
- **Secrets.** A `.trace` bundle stores the recording shell's environment in its table of contents. That
  includes tokens. Never run `xctrace export --toc` into a file, paste it, or attach a trace to an issue.
  `metal_trace.py` exports only the tables it needs (`TABLES` in the script). For the `recording:` line, it pipes
  the table of contents into memory and keeps only template, mode, duration, time limit and end reason. Nothing
  else from it is printed or written.
- Every measurement still records the machine line from RULES/NOTES, for example "M2 Pro 19-core GPU, macOS …,
  CrossOver …".

## Usage

```
tools/trace/metal_trace.py summary  <trace>  [--process NAME] [--window A:B] [--json]
tools/trace/metal_trace.py gaps     <trace>  [--top 20] [--min-gap-us 5] [--csv gaps.csv] [--json]
tools/trace/metal_trace.py compare  <traceA> <traceB>
tools/trace/metal_trace.py passes   <traceA> <traceB>  [--anchor-us LO:HI] [--thr-us 60] [--all]
tools/trace/metal_trace.py timeline <trace>  [--bucket-ms 100]      # GPU busy per bucket, to choose --window
tools/trace/metal_trace.py concurrency <trace>                       # where "compute alongside V/F" comes from
tools/trace/metal_trace.py perfstate <trace> [--window A:B --frames N] [--bucket-ms 100]   # GPU perf state over time
```

`perfstate` lists the `gpu-performance-state-intervals` track over time next to the target's GPU busy fraction
and idle-gap pattern: time per state, the state segments in order, a per-bucket timeline, and every drop to a
lower state (segments >= 5 ms) with the bucket before it. The track has only three levels, rows only while the
GPU is active, and every row says `is-induced = Yes` ("... due to active device conditions") even when nothing
was pinned. For real clocks use IOReport (`bench/gpufreq.c`, `M4DX_STATS_GPUFREQ=1`); see
research/gpu_perfstate.md.

`concurrency` splits "compute alongside V/F" by the compute work's command buffer: the same one as the render work
it ran with (overlap inside one queue), one with no render work (a compute or copy queue, or compute-only command
buffers), or another one with render work; and how much of it ran with render work submitted before the latest
present (the previous frame's: async compute next to the previous frame's rendering). See research/async_compute.md.

- `--process`: the target process, matched by substring. By default it's the non-WindowServer process with the
  most GPU time.
- `--window A:B` uses trace seconds, as Instruments shows them. `--window +A:B` is relative to the target's
  first GPU interval.
- A replay presents nothing. Pass `--frames N` with a window, for example
  `--process replay --window +0.8:1.8 --frames 60` for the #204 traces. Per-frame numbers are then the
  window's totals divided by N.
- `--cache DIR` keeps the exported tables, so later runs on the same trace take under a second.

## replay_frames.py: a replay trace cut at the replay's own frames

`--frames N` averages a window, idle between frames included. `replay_frames.py <trace> <replay out dir>` lines the
trace up with the traced run's `gpu.csv` (commit GPU start/end) and cuts frame k from its first commit's GPU start
to its last commit's GPU end, i.e. the replay's span. It prints per-frame medians (span, busy, idle in the span by
gap class, channels, overlap, compute alongside V/F by command buffer, command buffers, encoders); idle between
frames (Present's wait, parsing) is a class of its own. See research/oracles.md.

## passes: where two traces differ, render pass by render pass

`passes` lines up the render passes of a typical frame in two traces of the same scene, for example D3DMetal
(A) and M4DX (B), and lists the regions whose vertex or fragment time differs. It needs no encoder labels, so
it works on unlabelled Metal 4 traces.

1. **Frames.** Frames are cut at an *anchor*: a render pass whose fragment time is in `--anchor-us LO:HI`.
   By default, the tool tries trace A's longest passes until one marks exactly one pass in at least 80 % of
   both traces' frames. The frame rule's boundaries fall at different points in the two traces, so without
   an anchor the alignment is rotated. If no anchor is found, the `frames:` line says so.
2. **Typical frame.** The most common render-pass count, and the pass-wise median V/F time over the frames
   that have that count.
3. **Alignment.** Needleman–Wunsch on log fragment and vertex time. A pass on one side only costs `--gap`.
4. **Regions.** Runs of passes that differ by more than `--thr-us`, or exist on one side only, merged when
   at most 3 passes apart, with their V/F totals. `--all` also prints the whole aligned table with a
   cumulative dF.

Pass indices count render passes (encoders with vertex or fragment time) from the anchor. To find out what a
region is, map it to `M4DX_PASSLOG`'s `R` lines (attachments, load/store, end reason).

Example, HZD on M2 Pro 19-core GPU, macOS 27.0, CrossOver 26.3 (A = D3DMetal, B = M4DX 9a34a28 with
`M4DX_BARRIER_STAGES=narrow`):

```
frames:  anchor 1367-1850 us (auto)
  A passes    B passes       nA    nB       V A       V B       F A       F B        dV        dF
  79-82       88-102          4    15     1.617     2.069     4.350     6.404    +0.452    +2.054
  ...
  dF in these regions +1.792 ms of +1.710 ms in all (B - A)
```

That region is HZD's G-buffer: 5 color attachments plus D32S8 at 1905x1237, all Load/Store. HZD records it
across 14–21 command lists. D3DMetal draws it in one pass; M4DX ends the pass at every list end.

## Frames

- **burst** (#195's rule): GPU work is merged into bursts wherever it idles for no more than `--burst-ms`
  (1 ms). A frame ends at the end of the burst that contains a present (`ca-client-present-request` of the
  target). All GPU time between two frame ends, idle included, belongs to the frame.
- **submit**: a frame ends at the end of the last GPU work submitted before the present. Use it when the GPU
  never idles for 1 ms between frames. On M4DX it gives uneven frames, because M4DX commits work around the
  present.
- **auto** (default): burst. It switches to submit, with a warning, if burst finds fewer than 60 % as many
  frames as presents.

## Metal 4 "n/a" work

Instruments labels much of M4DX's Metal 4 GPU work "GPU Execution (n/a)", with no process, command buffer or
encoder. #195 had to guess at it. Its `gpu-submission-id` is still listed in
`metal-gpu-submission-to-command-buffer-id`, which gives the process, command buffer, encoder and CPU submit
time. The tool uses that table, which attributes about 85–95 % of the n/a rows.

The rest are "unattributed" rows, about 14 per frame on M4DX. Each is a ~2.5 µs compute-channel kick, one per
commit, most likely the queue's `MTLEvent` signal or wait. They count as the target's work unless you pass
`--strict`, and each one is its own encoder.

## summary metrics (per frame)

| row | meaning |
|---|---|
| GPU busy | union of the target's intervals on all channels |
| GPU idle | frame window − busy |
| V/F/C channel | summed interval time per channel. Nested intervals (depth ≥ 1) add up |
| hidden by overlap | channel sum − busy: GPU time that ran concurrently |
| V & F at once | wall time with both Vertex and Fragment busy |
| ≥ 2 encoders at once | wall time with intervals of two or more distinct encoders active |
| compute alongside V/F | wall time with Compute busy together with Vertex or Fragment |
| command buffers / commits | distinct command buffers with GPU work, and distinct commit ids. Metal 3 has no commit id, so commits = command buffers |
| encoders | distinct encoders, counted in the frame where they start. render = has V/F work |
| Metal 4 n/a | time Instruments showed as n/a, and the unattributed part of it |

## gaps classes

The tool takes every interval where the target's GPU work is idle inside a frame, at least `--min-gap-us` long.
Smaller ones are summed separately. Each interval is classified from the work that ends it ("next"). The next
work's **submit** time is the `metal-gpu-submission-to-command-buffer-id` timestamp, or GPU start − "CPU to GPU
latency".

| class | rule | reads as |
|---|---|---|
| cpu-late: present/drawable wait in gap | next submitted after the GPU went idle, and a present or `nextDrawable` wait (`ca-client-buffer-wait-interval`) of the target happened during the idle | the CPU was presenting or waiting on a drawable |
| cpu-late: frame boundary | as above, and the gap starts at the previous frame's end | the next frame's work wasn't submitted yet |
| cpu-late: mid-frame | as above, inside the frame | the CPU (game or layer) submitted late mid-frame |
| cpu-late: in driver | next submitted after idle, but its driver segment processing (`metal-driver-intervals`) began before the idle | the CPU part is in Metal's driver submit path |
| queued: submitted just before idle | submitted less than `--submit-lat-us` (100 µs) before the idle | effectively CPU-paced. On an idle M5 Max a new commit takes ~100 µs from submit to GPU start |
| queued: other process on GPU | already submitted, and other processes' GPU work covers ≥ 50 % of the gap | WindowServer etc. had the GPU |
| queued: unattributed kick (event/commit?) | already submitted, and the work before or after is an unattributed n/a kick | the GPU waits at a commit's event kick even though the work is there |
| queued: command-buffer boundary | already submitted, different command buffer | a cross-command-buffer dependency or scheduling |
| queued: encoder boundary | already submitted, same command buffer, different encoder | barrier, fence or encoder switch |
| queued: same encoder | same encoder | channel switch inside the encoder |

For cpu-late classes the tool splits the idle into "CPU submitted late" (next submit − idle start) and
"submit → GPU start". The second part is ~100 µs for a new commit and ~500 µs for the first command buffer after
a long idle on the M5 Max.

The trace has no table for `MTLEvent`/`MTLSharedEvent` signals and waits (none in the Metal System Trace or Game
Performance TOC). The unattributed kicks are the closest proxy.

`--top N` prints the N largest gaps with context:
- **prev** and **next**: channel, duration, command buffer, encoder and label of the work on each side.
- **late**: next submit − idle start.
- **lat**: submit → start.
- presents in the gap, and other processes' GPU time in the gap.

`--csv` writes every gap.

## Checked against earlier reports (M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3)

| trace | metric | earlier | metal_trace.py |
|---|---|---|---|
| live m4dx-warm (#195) | frames / present interval | 18 / 14.1 ms | 18 / 14.09 ms |
| | busy, V / F / C | 6.25, 1.94 / 3.07 / 1.54 | 6.255, 1.944 / 3.070 / 1.540 |
| | ≥ 2 enc, V&F, C with V/F | 0.19, 0.06, 0.09 | 0.187, 0.060, 0.090 |
| | commits | 16 | 16 |
| | command buffers / encoders | 46 / 242 (8 clean frames, n/a not attributed) | 53.5 / 248.5 (all frames, n/a attributed) |
| live d3dmetal-warm (#195) | busy, V / F / C | 9.46, 3.33 / 5.84 / 2.02 | 9.458, 3.330 / 5.837 / 2.015 |
| | ≥ 2 enc, V&F, C with V/F | 1.84, 1.10, 0.36 | 1.842, 1.100, 0.364 |
| | command buffers / encoders | 15 / 192 | 15 / 192 |
| replay main (#204, `ovl.py` window +0.8:1.8, 60 frames) | V / F / C, wall, hidden, V&F, C with V/F | 1.877 / 2.745 / 1.350, 5.837, 0.135, 0.084, 0.002 | identical |
| replay narrow (same) | | 1.860 / 2.737 / 1.313, 5.396, 0.514, 0.246, 0.111 | identical |

The #204 PR table (V 1.93, wall 6.00, …) used a slightly different window. Its ratios are the same.

The "hidden by overlap" row is the median of per-frame (sum − busy). #195 subtracted the medians instead, which
gives 0.27 vs 0.19 for M4DX and 1.89 vs 1.97 for D3DMetal.

"≥ 2 encoders at once" on the replay is higher than #204's 0.06 / 0.19: 0.099 for main and 0.415 for narrow.
`ovl.py` put every n/a interval into one encoder (`0x0`), so it under-counted. The tool attributes n/a work to
its real encoder.
