<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# `M4DX_TS_MERGE`: timestamps that don't end render passes (2026-12-25)

Satisfactory writes two timestamps per command list, one at its start and one at its end. The recorded frames (its main menu) have 159
per frame, the live first save about 116, 25 of them with a render pass open; HZD has 14, Hellblade and Artisan 2-3. M4DX ends the open encoder at every
timestamp, so a pass that Unreal records over several lists is cut at each list.

Machine for everything below: M2 Pro 16-core GPU (Apple8), macOS 27.2.1, x86_64 under Rosetta.

## Result

**Less GPU time, but only as a pair, only on top of PR #360, and opt-in, not recommended as a default (more long frames live, below):** `M4DX_TS_MERGE=pass` + `M4DX_EI_CARRY=1` with M4DX_COPY_TAIL, INPASS_SPLIT, PASS_WAR and ECL_WIDE on in both arms.
Recorded frames, 6 interleaved runs per arm, 95 % intervals (measured):

| scene | GPU ms per frame | GPU ms | GPU cycles | CPU instructions | render passes |
|---|---|---|---|---|---|
| megabase, hub view | 23.08 -> 21.30 (**-1.8**) | **-7.7 % +- 1.0** | -8.0 % +- 0.5 | -23 % | 89.7 -> 57.6 |
| first save | 14.91 -> 13.78 (**-1.1**) | **-7.6 % +- 0.3** | -7.9 % +- 0.3 | -18 % | 65.8 -> 50.2 |
| Artisan | 14.07 -> 14.35 (+0.3) | **+2.0 % +- 1.6** (slower) | +2.0 % +- 1.6 | -2 % | 70.0 -> 67.0 |
| Hellblade, HZD | not timed: the same passes with and without | | | | 52.8, 133.0 |

`pass` alone is not worth a PR: megabase -1.0 % +- 0.8 (without #360's switches), first save -1.9 % +- 1.6 (with them).

**For 60 fps at native resolution** (16.7 ms): the hub view runs live at about 21 ms (native60/budget-satisfactory.md), 4.4 ms too slow. If the 1.8 ms carry over to the game, that is about
40 % of the gap (derived; not enough alone). The walkway outside (34.5 ms, 18 ms too slow) was not measured with this. The first save is under 16.7 ms on average already and
gets 1.1 ms more room.

### Live, megabase hub view

Satisfactory, camera moving, 4 runs of 45 s per arm (M = #360's four switches, E = the same + both switches), M2 Pro, macOS 27.2.1, 25 Dec, run-satisfactory-20261225-120829:

| | M | E |
|---|---|---|
| GPU ms per frame (Metal HUD, mean of the runs' medians) | 19.3 | **16.8** |
| fps | 47.5 | **50.4** |
| frames over 33.4 ms, per minute | 21 (runs 43, 8, 12, 21) | **39** (36, 56, 31, 33) |

So the average is better and the long frames are worse. The cause is not known yet. Until it is, this should not become a default.

### Timestamps

In both saves: every one written, none 0, none out of order (megabase 1718, first save 1238, each off and on). More neighbours are equal now (320 -> 1097 and 293 -> 720 pairs):
a list inside a merged pass reads 0 time, the whole-frame order stays. **A game that measures one part of a pass with a pair of timestamps reads exactly 0 for it**, and the
first pair gets the whole time. One that divides by it or steers quality by it gets a wrong number. That alone makes it opt-in.

The sections below are in the order of the work; numbers there without a note were taken without #360's switches.

## Why passes still ended with `M4DX_TS_INLINE`

No case of the inline logic refuses. `stamp_inline` writes the stamp into the open encoder and then always ends it. That
was on purpose in #269 (fix_tsinline.md, "What's left"): the flag only moved the stamp, not the encoder boundary.

Satisfactory, 10 recorded frames, pass log of a CPU-only replay, per frame (stamps total 159.2):

| at the timestamp | per frame | what comes next |
|---|---|---|
| render pass open: written in it, **pass ends** | 34.4 | 15.7 the same targets again (a pure split), 10.5 the command buffer ends, 4.3 other targets, 2.0 a clear, 1.9 compute |
| compute encoder open: written in it, encoder ends | 17.7 | 11.5 the command buffer ends, 4.2 compute, 2.0 render |
| nothing open: goes into the next encoder, or one of its own | 106.2 | - |
| the call's first encoder: written, encoder stays open | 0.5 | - |

Some of the 10.5 are splits too: M4DX cuts the call into command buffers where no pass is open, and the stamp closed it.
With the change below 19.3 passes per frame go on.

60 stamps per frame have no GPU work between them and the stamp before in the same command buffer (a list's end, then the next
list's start).

## What Metal 4 allows

- [`writeTimestamp(granularity:after:counterHeap:index:)`](https://developer.apple.com/documentation/metal/mtl4rendercommandencoder/writetimestamp(granularity:after:counterheap:index:))
  in a render encoder "only guarantees all draws prior to this command are complete"; "the timestamp may also include
  subsequent operations" (MTL4RenderCommandEncoder.h, macOS SDK).
- [`precise`](https://developer.apple.com/documentation/metal/mtl4timestampgranularity/precise): "may cause splitting of command encoders".
  [`relaxed`](https://developer.apple.com/documentation/metal/mtl4timestampgranularity/relaxed): "may sample at command encoder boundaries".
- Not documented, measured in fix_tsinline.md: at most 4 stamps per encoder are written, later ones stay 0.

`bench/tspassbench.m`: two equal groups of draws into five colour targets and depth, 1816x1180, 60 repetitions, medians in us:

| stamp between the groups | GPU time | it reads | the end stamp reads |
|---|---|---|---|
| none, one pass | 1925 | - | 1925 |
| **pass split at the stamp (M4DX today)** | **1967** | 994 | 1967 |
| in the pass, Precise, after the fragment stage | 1925 | **1925** | 1925 |
| the same behind a queue barrier | 1926 | **1926** | 1926 |
| in the pass, Relaxed | 1926 | **1926** | 1926 |
| in the pass, Precise, after the vertex stage | 1926 | 34 | 1926 |

So a Metal stamp between two draws of a pass doesn't split the pass on Apple8: it costs nothing and reads the **end of the pass**. The vertex-stage
one reads the end of the vertex work, long before the pixels are done, which is wrong for D3D12. Holding the stamps and writing one at the pass's end
therefore gives the same values as Metal's own in-pass stamp, without its limit of 4 per encoder.

## What the game sees

D3D12 takes a timestamp when all earlier work has finished at the bottom of the pipe. Values must not go backwards.

| form | values |
|---|---|
| **reuse**: no GPU work since the previous stamp of the same command buffer, so take its value | Same meaning, same earlier work. Two values that were a few ticks apart are now equal. Order kept |
| **pass**: a stamp in an open pass is held; all stamps held in a pass share one, written at the pass's end | Same as today where the pass ends there anyway. Where the pass goes on, **later than today**: the end of the merged pass. Order kept, all earlier work done. Between two stamps in one pass the game reads 0, and the pass's first list gets the whole time. The sum over the frame stays |
| a Metal stamp between the draws | the same values as **pass** (bench above), but more than 4 per encoder are lost |
| today's value from a cheaper place | not possible: on a tile-based GPU the draws of one pass finish together, tile by tile, so "list 1 is done" has no time of its own before the pass ends |

### Does Unreal use the numbers for the picture?

- Dynamic resolution can: `r.DynamicRes.GPUTimingMeasureMethod` picks the GPU time of `stat unit` (default) or timestamp queries
  ([cvar list](https://indxzero.github.io/ue544cvarwiki/articles/r.dynamicres.gputimingmeasuremethod),
  [Epic's page](https://dev.epicgames.com/documentation/en-us/unreal-engine/dynamic-resolution-in-unreal-engine)). It works on the whole frame's GPU time, not
  on single lists.
- In the test bottle it is off: `bUseDynamicResolution=False` in Satisfactory's GameUserSettings.ini (Artisan's too). Then they are statistics
  (`stat gpu`, `stat unit`). Not checked: other games, and whether a frame total built from the lists' start/end pairs comes out
  the same. By the rule above it should: the union of the intervals doesn't change.
- What a person could notice: a per-pass GPU profile (`stat gpu`) puts the base pass on its first list.

## The switch

`M4DX_TS_MERGE=reuse` or `=pass` (which includes reuse); off by default; needs `M4DX_TS_INLINE` (default).

- `timestamps::work()` is called wherever queue.rs opens an encoder; a stamp may share the last slot only if that didn't happen since, in the same
  command buffer. No barrier of the app goes away: they stay with the encoder that takes them, as before.
- `Interp::held` / `Carry::held`: the slot of the stamps held in the open pass. `end_render` and `Carry::end` write it, behind the
  same queue barrier as before, before the store actions. The slot is booked for its query heap entries at once, in
  the command buffer of the pass, so ResolveQueryData, CPU jobs and helper threads work unchanged.
- `plan_chunks`: a timestamp no longer counts as the end of a pass, so helper chunks aren't cut there (that would encode the chunk twice).
- A stamp still flushes pending clears (they are earlier work) and still ends a compute encoder.

Passes that go on follow the rules that merge passes in other games already (`adopt_carry`): same targets, no occlusion query, no barrier on
them. The known limit of those rules (inpasstest scenario E: a UAV write after a read in a pass continued from the previous list needs `M4DX_INPASS_SPLIT=1`) now
also covers Satisfactory's passes; before, the timestamp happened to separate them.

## `M4DX_EI_CARRY`: joining lists that draw with ExecuteIndirect

In the Satisfactory megabase 26 list boundaries per frame lie between two lists that draw with ExecuteIndirect, and a pass can only go on if the next list's first
draw is a plain one. So holding the timestamps joins only 6.5 passes per frame there. The switch let an ExecuteIndirect of draws continue the pass by the same rules
(`adopt_carry`). **Without #360 it gives wrong pictures.** Artisan capture, 10 frames, pixels above 8/255 against off:

| arm | runs with wrong pictures |
|---|---|
| off; `M4DX_TS_MERGE=pass` | 0 of 3; 0 of 4 |
| `M4DX_EI_CARRY=1`, with and without `pass` | **8 of 8**, different every time, up to ~370,000 pixels |
| the same with one encoder thread; also without chunks; `M4DX_RR_NARROW=0`; `M4DX_BARRIER_STAGES=full`; `M4DX_INPASS_SPLIT=1`; `M4DX_RT_COMPRESS=0` | 3 of 3 each |
| the same with `M4DX_LIST_CARRY=0` | 0 of 3 |

With `M4DX_LIST_CARRY=0` the same passes are joined (670 passes, 250 joins in both), so joining as such is not the fault: a wait is missing. #360's switches bring it back:

| Artisan, `pass` + `M4DX_EI_CARRY` with | runs with wrong pictures |
|---|---|
| all four switches | **0 of 10** |
| all but COPY_TAIL; all but INPASS_SPLIT; all but PASS_WAR; only COPY_TAIL + ECL_WIDE | 0 of 3 each |
| **all but ECL_WIDE** | **3 of 3** |
| only ECL_WIDE | 1 of 2 |
| only COPY_TAIL; only INPASS_SPLIT + PASS_WAR; none | 2 of 2 each |

So `M4DX_ECL_WIDE` is the one it can't do without: #360's lost wait between a pixel shader and the next ExecuteCommandLists call's vertex shaders. A split pass happened to hide it.
**ECL_WIDE alone still failed in 1 of 2 runs, and that is not explained.** So `M4DX_EI_CARRY` and `M4DX_TS_MERGE=pass` both stay off, with one line in the log, unless all four
are on (`joining_is_safe`). `=reuse` joins nothing and needs none of them.

Two open points from the review: a join puts in a queue barrier only (`carry_in`), while `keep_in_pass` adds an encoder barrier because HZD's pictures were off in 0.04 % of the pixels
without it. The megabase replay's own noise (about 0.1 %) would hide a fault of that size. And it is not tested on the GPU whether a barrier in the middle of a pass holds back the
reading of indirect arguments, which the joins rely on. With all four Hellblade, the menu and
the first save are clean too (3 runs each, nothing above 8/255).

## With the sync switches of PR #360

Tree: this branch + #360 (e12426d). #360's `sync_fuzz_order` checks without a GPU that the encoded barriers order every two commands that touch the same memory.
Added for this (`FUZZ_TS=1`): a timestamp before and/or after about 3 of 4 commands. 3000 programs per set; programs with a missing order:

| | off | `pass` |
|---|---|---|
| #360's test switches (COPY_TAIL, INPASS_SPLIT, PASS_WAR, SYNC_CHAIN), three sets | 0, 0, 0 | 0, 0, 0 |
| shipped defaults | 152 | **275** |

(Without timestamps in the programs the defaults give 353 either way.) A timestamp that ends a pass happens to hide lost waits main has; `pass` takes that cover
away. **So `pass` belongs behind #360's switches, not before them.** `M4DX_ECL_WIDE` lies outside what this test sees. `M4DX_EI_CARRY` passes with 0 as well; its fault without ECL_WIDE
lies between calls, which this test doesn't cover. `FUZZ_TS=1` puts the timestamps in.

Passes with COPY_TAIL, INPASS_SPLIT, PASS_WAR and ECL_WIDE on, per frame, off -> `pass`: megabase 89.7 -> 83.2, first save 65.8 -> 60.8, Artisan, Hellblade and HZD
unchanged. Passes that end at a query: megabase 46.1 -> 1.0, first save 27.6 -> 0.

Pictures of `pass` with the four switches: Artisan, Hellblade, first save 0 pixels above 8/255 (2 runs each); HZD 0.0008 % against 0.0006 % between two runs of off.

`sync_fuzz_order_joined` runs all three sets with both switches, every sync switch and timestamps on, and fails if no pass went on with an ExecuteIndirect or no timestamp was held:


| 30,000 programs per set (seeds from 10001) | missing orders | passes that went on with an ExecuteIndirect | timestamps held |
|---|---|---|---|
| set 0 | 0 | 201 | 136,502 |
| set 1, vertex shaders write UAVs | 0 | 199 | 163,692 |
| set 2, constant buffers | 0 | 0: this set has no indirect draws | 290,956 |

The default 3000 programs give 15 and 19 joins.

An independent review ran 300,000 more programs with 1,277 joins: 0 missing orders; with that wait taken out 28 programs fail.

## First measurements, without the switches of #360

Recorded frames, 10 each, `tools/replay-ab.py` (branch replay-loops), interleaved runs, 95 % intervals of the paired differences. "Menu" is the main menu,
"megabase" the 830 h save in play with a still camera.

### Passes per frame

| | render passes, off | reuse | pass |
|---|---|---|---|
| Satisfactory menu | 133.1 | 133.1 | 113.8 |
| Satisfactory megabase | 89.7 | 89.7 | 83.2 |
| Artisan | 70.0 | 70.0 | 70.0 |
| Hellblade | 52.8 | 52.8 | 52.8 |
| HZD | 133.0 | 133.0 | 133.0 |

Passes that end at a query (timestamps, and any occlusion query): menu 36.1 -> 1.7 per frame, megabase 46.1 -> 1.0. In the megabase 38.6 of them
then end at the end of the list instead, because the next list starts with an ExecuteIndirect: the timestamp was not the only reason.

### GPU and CPU time

Off against each variant, 8 interleaved runs per arm. Measured on the M2 Pro (16-core GPU), macOS 27.2.1, x86_64 under Rosetta, 2026-12-25.

| capture | variant | GPU ms off -> on | GPU ms | GPU Mcycles | CPU instructions |
|---|---|---|---|---|---|
| megabase | pass | 22.79 -> 22.56 | -1.0 % +- 0.8 | -1.3 % +- 0.7 | -19.8 % +- 0.3 |
| megabase | reuse | 22.91 -> 22.77 | -0.6 % +- 0.9 (undecided) | -0.1 % +- 0.5 | -0.1 % +- 1.0 |
| menu | pass | 13.71 -> 13.28 | -3.1 % +- 1.5 | -4.0 % +- 1.5 | -12.5 % +- 0.2 |
| menu | reuse | 13.75 -> 13.68 | -0.5 % +- 1.0 (undecided) | -0.5 % +- 0.8 | -0.5 % +- 0.2 |

**In the megabase `pass` alone saves 1 % (0.2 ms).** The lists there draw with ExecuteIndirect, so the pass ends at the list boundary anyway.

Pictures: the menu has no pixel above 8/255 in 4 runs of `pass` and 2 of `reuse`. The megabase frames are not repeatable: off against off already differs by more than 8/255 in 0.09-0.15 % of the worst
frame's pixels (up to 197/255). The variants differ from off by 0.07-0.10 %, so inside that noise; a fault smaller than it would not show.

An earlier test with the timestamps between draws blanked in a copy of the menu capture (18 runs): 16.43 -> 15.54 ms, -0.90 ms +- 0.43 (6 of 6 rounds);
Mcycles -5.2 % +- 2.8. (The -6.6 % quoted elsewhere is from another evaluation of the same logs and I could not reproduce it.) `pass` encodes the same passes.

### Checks

- Unit tests: 85 of 85 on branch joined-passes (6 GPU tests are only run on request).
- timestamptest and tsordertest in the test bottle: 12/12, for off, reuse and pass, each with CPU and GPU resolve and with a cut at every list on four threads.
- Order of all stamps in the recorded frames: menu 1592 and megabase 1718 stamps, off, reuse and pass: all written, none 0, none out of order.

### Not tested

- Live: only the megabase hub view is evaluated; not the first save, the walkway or another game.
- Returnal: no recorded frames. It uses ExecuteIndirect, so the pair would act there; last, and only with Gioele's go.
- The megabase walkway.
- Wine tests (timestamptest, tsordertest) ran with the first commit only, not with `M4DX_EI_CARRY` or #360.
- Compute encoders still end at a timestamp: about 4 per frame in the menu and 10 in the megabase are followed by another compute encoder in the same command buffer.

## Run it again

    EXTRA="M4DX_COPY_TAIL=1 M4DX_INPASS_SPLIT=1 M4DX_PASS_WAR=1 M4DX_ECL_WIDE=1" VARIANTS="pass+ei" ROUNDS=6 out/m3vm4/wp-tspass/out/replay-tree/measure.sh satisfactory-mega

Pictures, timing and stamp order. The replayer in it is this branch + replay-loops + a print of the timestamp values (not committed).

## Decisions for Gioele and Matteo

1. Opt-in for now: a pair of timestamps around part of a pass reads 0, and the long frames in the megabase have to be explained first.
2. Artisan gets about 2 % slower (two measurements: +1.3 +- 1.3 without, +2.0 +- 1.6 with the switches), cause not known. If it is ever switched on, then per game.
3. #360 must go in first, and `M4DX_ECL_WIDE` should become a default whatever happens here: Artisan's frames show that a game can need that wait.

## PR text

> **Timestamps and ExecuteIndirect no longer end render passes (opt-in: `M4DX_TS_MERGE=pass`, `M4DX_EI_CARRY=1`)**
>
> Builds on #360, merge that first. Satisfactory writes two timestamps per command list and draws most lists with ExecuteIndirect; M4DX ended the render pass at both.
> With `M4DX_TS_MERGE=pass` a timestamp in an open pass waits for the pass's end and all of them share one stamp there, which is also what Metal's own in-pass
> timestamp returns on Apple8 (`bench/tspassbench.m`). With `M4DX_EI_CARRY=1` a list that starts with an ExecuteIndirect draw continues the previous list's pass.
> Both need #360's M4DX_COPY_TAIL, INPASS_SPLIT, PASS_WAR and ECL_WIDE and stay off without them (one line in the log): without ECL_WIDE Artisan's frames were wrong in
> every run. ECL_WIDE alone still gave wrong frames in 1 of 2 runs, which is not explained; with all four 0 of 10.
>
> Recorded frames, M2 Pro, macOS 27.2.1: 830 h megabase 23.1 -> 21.3 ms GPU (-7.7 % +- 1.0), first save 14.9 -> 13.8 ms (-7.6 % +- 0.3), Artisan +2.0 % +- 1.6 (slower);
> Hellblade and HZD encode the same passes. Pictures within the replay's own noise, all timestamps written and in order.
> Live, megabase hub view, 4 runs of 45 s per arm: GPU 19.3 -> 16.8 ms, 47.5 -> 50.4 fps, **but frames over 33.4 ms went from 21 to 39 per minute**. The cause is not known yet, so this is
> not recommended as a default.
>
> Opt-in also because of what a game reads: a pair of timestamps around part of a merged pass gives exactly 0, and the first pair gets the whole time. Order and frame total stay.
> The new test `sync_fuzz_order_joined` checks the barriers of joined passes and fails if none was joined. Details: research/timestamp_pass.md.
