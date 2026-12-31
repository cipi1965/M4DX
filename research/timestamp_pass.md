<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# `M4DX_TS_MERGE`: timestamps that don't end render passes (2026-12-25)

Satisfactory writes two timestamps per command list, one at its start and one at its end. The recorded frames (its main menu) have 159
per frame, the live first save about 116, 25 of them with a render pass open; HZD has 14, Hellblade and Artisan 2-3. M4DX ends the open encoder at every
timestamp, so a pass that Unreal records over several lists is cut at each list.

Machine for everything below: M2 Pro 16-core GPU (Apple8), macOS 27.2.1, x86_64 under Rosetta.

## Result

**`M4DX_TS_MERGE=auto` is the default since 2026-12-31** (`=0` turns it off; live runs in "Live, for the default"; section "join only where a timestamp cut the pass"): Satisfactory's hub -8.0 % GPU time, first save -8.5 %, Artisan unchanged.
It encodes the same passes in Satisfactory as the older pair `pass` + `M4DX_EI_CARRY=1`, which the rest of this page measured; those two are only for measurements now.

**The pair: less GPU time, but only together, opt-in, not recommended as a default (a less even rhythm live, below):** `M4DX_TS_MERGE=pass` + `M4DX_EI_CARRY=1` with M4DX_COPY_TAIL, INPASS_SPLIT, PASS_WAR and ECL_WIDE on in both arms.
**The times in this table and the live table below were taken with these four switches. The code now asks for a fifth, `M4DX_SYNC_CHAIN`** (below), which was off in both arms. The comparison stays fair;
the fifth switch cost 0 to 0.4 % GPU time by itself (research/lost_waits.md). With all five there is one short live run (`satpace`, below).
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

### Live, Satisfactory

M = #360's four switches, E = the same + both switches; 4 starts per arm; V-sync off; M2 Pro, macOS 27.2.1, 25 Dec. Megabase hub view, camera moving, 45 s per start
(run-satisfactory-20261225-120829); first save, 20 s per start (run-satisfactory-20261225-124402).

| | megabase M | E | first save M | E |
|---|---|---|---|---|
| GPU ms per frame (Metal HUD, mean of the starts' medians) | 19.3 | **16.8** | 15.16 | **14.04** |
| frames M4DX presented per second | 47.4 | **50.3** (+6.3 % +- 2.7) | 68.3 | **74.3** (+8.8 % +- 1.4) |
| of these shown on the display, per second (estimated) | - | - | about 64.8 | about 68.8 (+6 %) |
| pace error, ms (rms distance from an even rhythm) | 9.6 | 10.2 | 12.7 | **17.7** |
| pictures put up late or never shown, per minute | 2.7 | **43** | about 210 (estimated) | **about 330** (estimated) |
| standing longer than 33.4 ms, ms per s | 3.9 +- 3.8 | 7.7 +- 2.9 | 4.1 +- 0.9 | 4.3 +- 1.2 |

The Metal HUD's own fps leave out dropped pictures, so they are not used here. The first save's estimates come from the difference of the two rates; an earlier count gave 97 and 151.

So the average is better in both scenes and the rhythm is less even. (Megabase frames over 33.4 ms by the HUD's list: 21 -> 39 per minute.) The rows on evenness, but for
the first save's estimate, are from local/claude/native60/pacing-1225.md, section 7. By that evaluation nearly the whole difference in the megabase is finished pictures that are put up late. **Likely cause, not proven:** M4DX's present thread hears late
that a frame is done, because it waits for Metal's commit feedback. M probably has the same fault, hidden by its longer frames. Until it is settled this should not become a default.

`satpace` tested that in the megabase, with **all five** sync switches in every arm, 2 starts of 45 s per arm (run-satisfactory-20261225-132714, build 037b27b). By its limits, fixed beforehand, it is
**undecided**: E's late pictures were under the 20 per minute it asked for in one of the two starts.

| | late per minute | standing over 33.4 ms, ms/s | pace error ms | fps (HUD: dropped pictures left out) | GPU busy ms |
|---|---|---|---|---|---|
| M | 3.9, 4.0 | 4.8, 4.5 | 10.5, 10.7 | 47.3, 48.5 | 16.48, 16.39 |
| E, joined | 14.8, 32.5 | 5.3, 5.8 | 9.6, 9.3 | 49.7, 48.8 | 14.17, 15.54 |
| E + `M4DX_PRESENT_WAKE=event` (branch present-wake) | 2.7, 2.7 | 6.0, 2.0 | 9.5, 8.0 | 48.4, 49.7 | 15.72, 15.83 |
| E + `M4DX_PRESENT_QUEUE=inline` | 1.3, 0.0 | 0.9, 1.7 | 7.9, 8.0 | 50.0, 50.6 | 14.33, 14.69 |

Both ways of not waiting for commit feedback take the late pictures away, which fits the cause. That inline looks best was seen after the run; `satinline` tests it with limits set beforehand.

### Timestamps

In both saves: every one written, none 0, none out of order (megabase 1718, first save 1238, each off and on). More neighbours are equal now (320 -> 1097 and 293 -> 720 pairs):
a list inside a merged pass reads 0 time, the whole-frame order stays. **A game that measures one part of a pass with a pair of timestamps reads exactly 0 for it**, and the
first pair gets the whole time. One that divides by it or steers quality by it gets a wrong number. That alone makes it opt-in.

**`auto` gives them values of their own since 2026-12-28.** A timestamp held in a pass gets its share of the time from the last stamp before the pass to the pass's end,
by the draws recorded before it, each counted the same (`timestamps.rs` `Part`). That is an estimate, not a measurement: the order is right, a part that draws never reads 0, and
the parts add up to the real time from the stamp before the pass to its end. Where no estimate is possible the timestamp ends the pass as without the switch: no earlier stamp in
the command buffer, `M4DX_TS_MODE=cb`, and in a game whose GPU reads the entries (from the first such read on; one line in the log). `tspasstest` checks all three; with the older `pass`
it fails in 29 of 30 runs (M5 Max, macOS 27.2.1).

Megabase again with these commits' predecessor, 6 starts of 45 s per arm, `auto` against off (M2 Pro, macOS 27.2.1, build 42a9a51, run-satisfactory-20261228-051751): fps 49.6 -> 52.2
(+5.2 % +- 1.2), GPU cycles per frame -9.9 % +- 3.2; frames never shown per minute 2.7 -> 2.0, frames over 33.4 ms 0.16 % -> 0.15 %. The late pictures of the live table above are gone, also
without `M4DX_PRESENT_WAKE=event`.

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

`M4DX_TS_MERGE=auto` (the default), `=0` (off), or `=reuse` / `=pass` (which includes reuse) for measurements; needs `M4DX_TS_INLINE` (default).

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
**ECL_WIDE alone still failed in 1 of 2 runs, and that is not explained.** So `M4DX_EI_CARRY` and `M4DX_TS_MERGE=pass` both stay off, with one line in the log, unless these four and
`M4DX_SYNC_CHAIN` ("The fifth switch", below) are on (`joining_is_safe`). `=reuse` joins nothing and needs none of them.

Both points from the review are answered. A barrier in the middle of a pass holds back the reading of indirect arguments, which the joins rely on (`indbar`, M2 Pro: without a
barrier 60 of 60 draws missing, with any mid-pass barrier 0 of 60). And the queue barrier alone (`carry_in`) is enough for what earlier passes and dispatches wrote: next section.
With all four Hellblade, the menu and
the first save are clean too (3 runs each, nothing above 8/255).

## Is the queue barrier enough when a pass goes on?

`keep_in_pass` adds an encoder barrier to its queue barrier, because HZD's pictures were off in 0.04 % of the pixels without it; `carry_in` didn't. One of five joined Artisan runs had shown a
picture off by up to 10/255. M2 Pro, macOS 27.2.1, five sync switches everywhere:

- `carried_pass_on_the_gpu` (new, run on request): the second part of a pass reads what was written before the pass. Colour target, depth buffer, a pixel shader's or a dispatch's
  buffer: 0 of 200 runs wrong with the queue barrier alone; without a barrier 200 of 200.
- Artisan, runs with a pixel off by more than 8/255: unjoined **1 of 20** (one pixel, 11/255), always joined 0 of 20, joined with the encoder barrier 0 of 20. So the replay has such a pixel
  now and then by itself, and the one joined run proves nothing.
- Always joined does differ from unjoined all the time by very little: 23 of 2.1 million pixels by 1/255 in the first frame, up to 6/255 later, the same in every run. Cutting every pass
  at the list end (`M4DX_PASS_CARRY=0`) does the same kind of thing (8 pixels by 1/255, later up to 7/255). A missing wait would change from run to run. Probably rounding when a target is
  stored and loaded between two parts (a guess). `auto` doesn't join in Artisan.
- First save, 10 runs each of off, `auto`, `auto` with the encoder barrier: 4.6, 4.4, 4.4 pixels above 8/255 per 10 frames. Hub: 10,900, 11,100, 12,000, too noisy to say more.

In Artisan's three joins no barrier is pending at all, in the hub in 0.7 of 32 and in the first save in 1 of 16 per frame. Joins made by the switches here now get the encoder barrier too,
as a precaution: it costs nothing measurable (hub +0.04 % +- 0.19 GPU time, first save -0.14 % +- 0.82). Passes that main continues already are unchanged.

## `M4DX_TS_MERGE=auto`: join only where a timestamp cut the pass

`pass`, and a list that starts with an ExecuteIndirect continues the pass only if a timestamp stood between the two lists' draws (`Interp::stamped`, `stamp_between`);
`M4DX_EI_CARRY` isn't needed. A timestamp makes everything after it wait, so a pass cut there costs the store, the load and the overlap of the next part's vertex work with
this part's pixels. One cut at a bare list end keeps that overlap: in Artisan's G-buffer the second part's vertex work (1.67 ms) covers all of the first part's pixel work
(0.75 ms), and joining the two loses more than the store and load save.

Joins per frame in the recorded frames: Satisfactory hub 32.1, first save 15.6, walkway 33.8, all at a timestamp; Artisan 3, none at one; HZD and Hellblade 0. So `auto` encodes
the unjoined passes in Artisan and those of `pass` + `M4DX_EI_CARRY=1` in Satisfactory. GPU ms, five sync switches in every arm, 6 rounds (Artisan 8), rotated order, 95 % intervals
(M2 Pro, macOS 27.2.1, 2026-12-25):

| | off | `pass` + `EI_CARRY` | `auto` |
|---|---|---|---|
| megabase, hub | 22.95 | -8.00 % +- 0.27 | -7.99 % +- 0.48 |
| first save | 14.90 | -8.16 % +- 0.25 | -8.45 % +- 0.21 |
| Artisan | 14.14 | **+1.51 % +- 0.70** | +0.08 % +- 0.16 |

`sync_fuzz_order_joined_auto`: 90,000 programs, 0 missing orders, 288 joins with an ExecuteIndirect. Not run: a live game, the Wine timestamp tests.

## Live, for the default

M2 Pro, macOS 27.2.1, native resolution, off -> `auto`, 2026-12-28 to 31. 95 % intervals. "Valid": runs without a network reconnect during or just before the measurement.

| game | runs | fps |
|---|---|---|
| Satisfactory, megabase | 5+5 valid | 46.15 -> 48.37, +4.8 % [+4.0, +5.6] |
| | all 8+8 | +5.7 % [+4.3, +7.1] |
| Horizon Zero Dawn | 7+9 valid | 49.15 -> 49.08, -0.14 % [-0.93, +0.64] |
| | all 10+10 | +0.13 % [-0.65, +0.90] |
| Hellblade | 22+10 valid | -0.17 % [-0.98, +0.65] |
| Artisan | 7+7 valid | +0.35 % [-0.32, +1.03] |
| | all 12+12 | +0.10 % [-0.40, +0.61] |

- No GPU error. Late pictures, the reason it wasn't a default at first: Satisfactory 4.0 -> 4.3 a minute (p 0.41), frames over 33 ms 34 -> 29 a minute; Artisan late pictures
  1.1 -> 1.7 a minute, standing time 0.37 -> 0.50 (p 0.37); HZD frames over 25 ms 5.63 -> 4.98 %.
- Hellblade's first series missed the limit of -1 % (-1.03 % [-1.87, -0.20], 17 of 24 runs disturbed); the control series passed.
- Satisfactory clips, 3+3: no major pop, small ones 4, 10, 3 against 8, 5, 3.
- Not measured live: other games, other GPUs.

## With the sync switches of PR #360

Tree: this branch + #360 (e12426d). #360's `sync_fuzz_order` checks without a GPU that the encoded barriers order every two commands that touch the same memory.
Added for this (`FUZZ_TS=1`): a timestamp before and/or after about 3 of 4 commands. 3000 programs per set; programs with a missing order:

| | off | `pass` |
|---|---|---|
| #360's test switches (COPY_TAIL, INPASS_SPLIT, PASS_WAR, SYNC_CHAIN), three sets | 0, 0, 0 | 0, 0, 0 |
| shipped defaults | 152 | **275** |

(Without timestamps in the programs the defaults give 353 either way.) A timestamp that ends a pass happens to hide lost waits main has; `pass` takes that cover
away. **So `pass` belongs behind #360's switches, not before them.** `M4DX_ECL_WIDE` lies outside what this test sees. `M4DX_EI_CARRY` passes with 0 as well; its fault without ECL_WIDE
lies between calls, which this test doesn't cover. That run had SYNC_CHAIN on; without it see "The fifth switch". `FUZZ_TS=1` puts the timestamps in.

Passes with COPY_TAIL, INPASS_SPLIT, PASS_WAR and ECL_WIDE on, per frame, off -> `pass`: megabase 89.7 -> 83.2, first save 65.8 -> 60.8, Artisan, Hellblade and HZD
unchanged. Passes that end at a query: megabase 46.1 -> 1.0, first save 27.6 -> 0.

Pictures of `pass` with the four switches: Artisan, Hellblade, first save 0 pixels above 8/255 (2 runs each); HZD 0.0008 % against 0.0006 % between two runs of off.

### The fifth switch, `M4DX_SYNC_CHAIN`

The second review ran the same 90,000 programs with only the four switches the guard asked for then. Programs with a missing order:

| | set 0 | set 1 | set 2 |
|---|---|---|---|
| four switches, with or without `M4DX_EI_CARRY` | 38 | 53 | 55 |
| + `M4DX_TS_MERGE=pass`, with or without `M4DX_EI_CARRY` | **60** | **116** | **67** |
| + both + `M4DX_SYNC_CHAIN=1` | 0 | 0 | 0 |

A pass split at a timestamp also hides the waits lost in two transitions with nothing between them. The recorded pictures showed no fault from it. The test had hidden the gap by turning SYNC_CHAIN on
itself. Now the tests turn on exactly the list the guard checks (`JOIN_NEEDS`), and `sync_fuzz_order_joined_needs` leaves out one at a time:
of 3000 programs (set 0) 170 lack an order without COPY_TAIL, 46 without INPASS_SPLIT, 33 without PASS_WAR, 11 without SYNC_CHAIN. ECL_WIDE lies outside what these programs show; the test only checks that the guard asks for it.

`sync_fuzz_order_joined` runs all three sets with both switches, the five sync switches and timestamps on, and fails if no pass went on with an ExecuteIndirect or no timestamp was held:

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

- Unit tests: all pass on branch joined-passes-main (the GPU tests are only run on request). `pacer_caps_rate` goes by the clock and can fail on a busy Mac.
- timestamptest and tsordertest in the test bottle: 12/12, for off, reuse and pass, each with CPU and GPU resolve and with a cut at every list on four threads.
- Order of all stamps in the recorded frames: menu 1592 and megabase 1718 stamps, off, reuse and pass: all written, none 0, none out of order.

### Not tested

- Live: the megabase hub view and the first save with four switches, the megabase shortly with five; no other game.
- Returnal: no recorded frames. It uses ExecuteIndirect, so the pair would act there; last, and only with Gioele's go.
- The megabase walkway.
- Wine tests (timestamptest, tsordertest) ran with the first commit only, not with `M4DX_EI_CARRY` or #360.
- Compute encoders still end at a timestamp: about 4 per frame in the menu and 10 in the megabase are followed by another compute encoder in the same command buffer.

## Run it again

    EXTRA="M4DX_SYNC_CHAIN=1 M4DX_COPY_TAIL=1 M4DX_INPASS_SPLIT=1 M4DX_PASS_WAR=1 M4DX_ECL_WIDE=1" VARIANTS="pass+ei" ROUNDS=6 out/m3vm4/wp-tspass/out/replay-tree/measure.sh satisfactory-mega

Pictures, timing and stamp order. The replayer in it is this branch + replay-loops + a print of the timestamp values (not committed).

## Decisions for Gioele and Matteo

1. Opt-in for now, and then only `auto`: a pair of timestamps around part of a pass reads 0, and the late pictures have to be settled first (`satinline`, `satcombo`).
2. `pass` and `M4DX_EI_CARRY` stay as switches for measurements: together they make Artisan 1.5-2 % slower, `auto` doesn't.
3. `M4DX_ECL_WIDE` should become a default whatever happens here: Artisan's frames show that a game can need that wait.
