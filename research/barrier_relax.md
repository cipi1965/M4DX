<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# M4DX_BARRIER_RELAX: barriers that order nothing new (2026-12-11)

Default on since 2026-12-11 (unset or `1` = all three; letters `q`, `c`, `f` pick a subset; `0` = the old encoding,
byte for byte), after the M2 Pro live A/B in §"Apple8 live" below. Only in the default barrier mode (not `M4DX_BARRIERS=novis|none|always`, not `M4DX_LIST_SYNC=1`).

Motivation: the live Hellblade passlog on the M2 Pro (Apple8, where an MTL4 barrier or encoder boundary costs
6–20 µs; ~0 on the M5 Max) left two serialisation targets after #305: the frame-start compute encoder (~75
dispatches and ~220 CopyBufferToTexture uploads per frame, every copy with an encoder barrier, an All→All queue
barrier and a wait for everything after it) and the region after the G-buffer (passes chained by `Q 2 2`
render-target-order waits and the producer barriers that follow them).

## The rules

Background (NOTES.md, P5): a *queue* (consumer) barrier inside an encoder orders the encoder's later commands
in its 'before' stages after the 'after' stages of the work committed to the queue before the encoder; it
doesn't order anything earlier in the same encoder (an *encoder* barrier does that). A *producer* barrier at
an encoder's end makes later queue work wait for that encoder.

### `q`: one queue barrier per stage pair in an open compute encoder (`Sync::qbar`)

The set of work "before the encoder" can't change while the encoder is open. So once a queue barrier in the
compute encoder made its Dispatch (Blit) stage wait for stages A of earlier encoders, a later queue barrier in
the same encoder that asks for a subset of A for the same stage waits for nothing new; its Device visibility
was applied by the first one (earlier encoders can't write anything after it). The later one is left out; the
encoder barrier that goes with it (ordering the encoder's own earlier work) stays. Coverage starts empty for a
new encoder (all stages for `Sync::internal`'s and the ExecuteCommandLists barrier's encoders, which begin with
All→All), only barriers M4DX notes in `qbar` count, and it is dropped when the encoder ends.

Typical case: Hellblade's frame-start encoder takes `Q 1800001b 8000000` (or All) when it opens; its first
copy's All→All queue barrier then covers every later `Q 8000000 8000000`, `Q 800001b 8000000`, `Q 7fff…
18000000` (after each copy) and every later copy's All→All.

### `c`: no encoder barrier between independent copies (`Sync::copy_follows`)

A copy in the open compute encoder (`transfer_continue`, and `Sync::copy` with `M4DX_COPY_NARROW`) skips its
Dispatch|Blit→Dispatch|Blit encoder barrier when, since the encoder's last encoder barrier (or its start), only
copies were encoded, and none of them writes what this copy reads or writes or reads what it writes. Accesses
are tracked as (resource, range): a buffer byte range, or a texture subresource (mip, array slice, plane;
texture→texture copies of depth formats count as the whole texture). Dispatches, own passes, conversion
kernels, staged copies and anything without known operands (`transfer_encoder`) end the run; so do NULL
(aliasing/UAV) barriers. Transitions between the copies don't: they order later *shader* work, which still
waits for every copy (`pending_all` is unchanged, so the next dispatch takes the Dispatch|Blit→Dispatch encoder
barrier, and the next encoder its queue barrier). D3D12 doesn't order copies to different resources or
subresources without a barrier either; aliased placed resources need an aliasing barrier between them, which
ends the run.

Typical case: Hellblade uploads texture mips and slices from one upload buffer, a COPY_DEST→SRV round trip around
each (`B t c0 400`, `T copy_b2t`, `B t 400 c0`), into a few textures, each copy a different (mip, slice).

### `f`: render-target order already covered (`Sync::rt_fence`)

`Sync::pass` makes a render pass wait Fragment→Fragment when an attachment was written by an earlier pass since
the last copy or own pass (`attachments`): D3D12 orders RT/DSV writes without barriers. With `f`, when a
render pass N that **began** with a queue barrier whose 'after' and 'before' both include Fragment, encoded at
least one draw and ends with a producer barrier covering Fragment (`Sync::end`), the list forgets the
attachments written before N: every later pass's fragment work waits for N (producer), and N's waited for all
fragment work before it (its start barrier), so the order with those writers holds transitively. N's own
attachments stay. Only passes opened and ended by the same list's Interp (not carried ones, not clear passes).

A pass that no longer needs the `Q 2 2` (and nothing else is pending for render work) also ends without a
producer barrier, so the passes after it no longer wait for it: that is where overlap comes from.

## What was not changed, and why

- **The queue barrier after a dispatch's encoder barrier whose 'after' stages the encoder already waited for
  at its start** (the live analysis's first hypothesis): that is `q`, generalised (coverage per stage, from
  any earlier queue barrier M4DX noted in the encoder).
- **Region after the G-buffer (`Q 800001b 2`, in-pass `q 800001b 2`)**: these come from D3D12 transitions
  (the G-buffer RTs and depth going to SRV, the depth back to DEPTH_WRITE inside the next pass). They are
  needed: a Metal queue barrier waits for *every* earlier command in its stages, not for the writer of the
  transitioned resource, so the first pass after the transitions serialises behind the G-buffer and its
  producer serialises everything after it. Removing that needs resource-level dependencies (MTL4 fences
  between the writer's and the reader's encoders), a different design (research/barrier_ceiling.md measured
  the barrier-level ceiling on hzd4 at −1.4 %). The `Q 2 2` waits there (K d clear, the 48×48 volume passes)
  are `f`'s.
- **(c) Device-visibility flush points**: no visibility option was narrowed. `MTL4VisibilityOptionNone` on
  barriers that order writes is not provably correct (a queue barrier inside a render encoder already proved
  not to make writes visible on its own, research/pass_split.md); `q` and `c` remove ~560 of the ~770
  visibility points per hb1 frame by removing the barriers themselves.
- **`M4DX_COPY_NARROW`**: not proposed as a default. With RELAX=1 it adds nothing on hb1 (same census, same
  GPU time, images byte-identical), and research/overlap2.md left it unproven by `copysynctest` (scenario C/D
  failures in some batches that weren't attributable to one flag). `c` gets the copy-run part of its benefit
  without trusting resource states.

## Data

Machine for everything below: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3, AC power**, replays with
`M4DX_TEX_USAGE_NARROW=1 --uav-barriers`, the branch's own build, flag off (`=0`) vs on. The M5 Max shows
little barrier cost (the brief's premise); this needs an **M2 Pro live A/B** (Hellblade) before anything else.

### Barriers per frame (`tools/replay/relax_census.py`, `M4DX_PASSLOG`, medians over frames 5–59)

| | hb1 off | hb1 `q` | hb1 `c` | hb1 `f` | hb1 `=1` | ret1 off | ret1 `=1` | hzd4 off | hzd4 `=1` |
|---|---|---|---|---|---|---|---|---|---|
| `Q` queue barrier, encoder start / next dispatch | 77 | 53 | 77 | 71 | 47 | 270 | 106 | 218 | 156 |
| of them `Q 2 2` (render-target order) | 27 | 27 | 27 | 21 | 21 | 56 | 45 | 63 | 57 |
| copy encoder barrier `te` | 267 | 267 | 6 | 267 | 6 | 4 | 4 | 28 | 13 |
| copy All→All queue barrier `tq` | 267 | 1 | 267 | 267 | 1 | 4 | 4 | 28 | 7 |
| producer `P` | 59 | 59 | 59 | 53 | 53 | 119 | 108 | 172 | 166 |
| `e` between dispatches (unchanged) | 23 | 23 | 23 | 23 | 23 | 163 | 163 | 62 | 62 |
| all Device-visibility points (Q q P p e te tq v E I) | 767 | 477 | 504 | 755 | **205** | 677 | **497** | 558 | **455** |

(main's passlog has no `te`/`tq` lines; the off column is this branch with the flag off, which encodes exactly
as main.) M4DX_STATS `barriers` (queue barriers only) per frame: hb1 302 → 120, ret1 66 → 46.

Hellblade's frame-start encoder (hb1 frame 30): opens with `Q 800001b 8000000`; its first copy takes the only
All→All of the encoder; 23 later queue barriers (`Q 8000000 8000000`, `Q 800001b 8000000`, `Q 7fff… 18000000`)
and 266 copy queue barriers go (`Qs` / `tqs`); 261 of 267 copy encoder barriers go (`tes`): the uploads
alternate between textures and (mip, slice) pairs, never the same subresource twice in a run.

`COPY_NARROW=1` on hb1: without RELAX it turns each copy's All→All into an `emit` Blit→Blit `Q` (Q 77 → 345),
with RELAX=1 the census is the same as RELAX=1 alone (vis 201 vs 205).

### Images

- hb1, 60 frames: flag on vs off **byte-identical** (60/60 PNGs equal; also `COPY_NARROW=1` with and without
  RELAX).
- hzd4, 60 frames: on vs off worst 0.0017 % of pixels; off vs off 0.0018 % (replay noise).
- ret1, 60 frames: this replay is not deterministic: off vs off mean 0.25 % / worst 0.60 % of pixels; on vs off
  mean 0.30 % / worst 0.64 %, `q` 0.29/0.74, `c` 0.26/0.57, `f` 0.18/0.42 — all inside the off-vs-off band.

### GPU time (tools/replay/m2ab.sh, interleaved rotation, `--no-images`, m2ab_agg.py paired medians)

| capture, rounds | arm | GPU busy ms | vs off |
|---|---|---|---|
| hb1, 8 | off / `=1` | 3.884 / 3.432 | **−11.5 %** [IQR −11.7, −11.0], Mcycles −11.8 %, 8/8 rounds |
| hb1, 6 | `q` | 3.869 | +0.0 % |
| hb1, 6 | `c` | 3.422 | **−11.4 %** |
| hb1, 6 | `f` | 3.872 | +0.2 % |
| hb1, 6 | `=1` | 3.420 | −11.5 % |
| hb1, 6 | `=1` + `COPY_NARROW=1` | 3.420 | −11.4 % (nothing on top) |
| ret1, 6 | off / `=1` | 7.217 / 7.162 | −0.5 % [IQR −1.3, +0.1] (noise) |

GPU clock 1590–1618 MHz in every run. On the M5 Max the whole hb1 gain is `c`: an encoder barrier between two
copies waits for the earlier copies to finish, and Hellblade issues ~260 small uploads per frame (1×1 to 32×32
mips), so presumably most of the gain is restored overlap between them, as bench/dispatchbench.m found for
small dispatches (research/m3vm4_sync.md's `bl` case measured larger copies, where it made no difference). `q` and `f` remove ~300 queue/producer barriers per hb1 frame (~165 per ret1
frame) at no measurable cost or gain here, which is what the M5 Max shows for queue barriers
(research/dispatch_overlap.md); on Apple8 each costs 6–20 µs live (research/m3vm4_sync.md), so they are
the part that needs the M2 Pro.

**Counter pitfall (fixed in tools/replay/m2ab_agg.py):** the agg's per-frame `encoders` / `barriers` /
`commits` used to be the *last* `m4dx stats:` window's counts divided by all frames. The windows are ~2 s of
wall time, so the last one covers 3 or 4 windows' worth of the replay depending on timing: hb1's identical
encodings read 45.5 or 56.3 encoders/frame in different runs (last-window counts 2504 vs 3685, run totals 4021
in every run of every arm). The Mac mini's m4c1 report of `f` raising encoders 249.9 → 262.0 and barriers
630 → 650 per frame has that signature (both rise together). The agg now sums every window and divides by all
frames: hb1 encoders/frame 67.0 in all six arms, barriers off 451 / `f` 439 / `=1` 176. On hzd4 (single runs,
all windows summed) `f` changes neither render nor compute encoder counts (R 8549, C 1866 vs 1867: one
compute encoder, within run-to-run variation of timestamp/query work) and removes 352 producer barriers and
352 `Q 2 2` over the replay.

**Second counter pitfall: speculative chunk encodes (fixed in stats.rs / submit_chunks).** With
`M4DX_QUEUE_THREADS` (default 2) a helper encodes a chunk of a call from a *predicted* start state (the
SyncTail that chunk began with last time); when the previous chunk actually ends in another state (or the chunk
has to wait for the GPU, DEFERRED), the helper's encode is dropped and the queue thread encodes the chunk again.
The dropped encode's `encoders`, `barriers`, `barrier_kinds`, `cenc`, `cfold` and `pass_end` were counted
anyway; the passlog only keeps the committed encode. On hzd4 (M5 Max) 62 of 240 helper chunks missed, and
6872 of the 17958 encoders counted over the replay came from dropped encodes. That is why the Mac mini saw
`f` raise `encoders` (+11/frame) and `barriers` (+17/frame) on m4c1 with an identical passlog: on that
capture `f` presumably changes which chunks miss their prediction (the tail's `attachments` is part of the
predicted state), so more work is encoded twice; not reproduced on hzd4/hb1 here (hb1 has no helper chunks),
the new `spec_miss_<why>` census on m4c1 will say. The second encode is a CPU cost on the queue thread, not
extra GPU work. Now a helper's counts are held on its thread (`stats::Held`) and counted only when its chunk
is committed; dropped ones go to `spec_dropped_encoders` / `spec_dropped_barriers`, and each miss is
classified in `barrier_kinds` as `spec_miss_<why>` (carried, pending, attachments, geo, uav, states, undef,
timestamps). hzd4 after the change: `encoders` 11088 = render 8549 + compute 1869 + clear passes 670 (the
passlog's count), misses all `spec_miss_geo` (59) / `spec_miss_pending` (3), the same with `f`. The tail's
attachments are now kept sorted (a set; order never mattered to the encoding), so order alone can't make a
prediction miss. Encoding is unchanged: hb1 images byte-identical to the previous build for `0`, `f`, `=1`. Counters now match the passlog exactly on hzd4: `barriers` 28154 (off) / 22863 (`=1`) = the passlog's
Q+q+P+p+v+tq+I lines. Before and after the sort, hzd4's misses are the same with and without `f` (59 geo, 3
pending, 62 of 240 chunks): `f` caused no extra miss there. vkd3d with `=1` on this build: 564/599 (the two
sdk_configuration timeout flakes passed), run-tests 85/85 with `=1` and unset.

hzd4 short m2ab with the fixed agg (4 rounds; round 4 dropped, `f` ran at 1193 MHz there): encoders/frame off
299.1, `f` 299.0, `=1` 299.0; barriers/frame 715.5 / 701.8 / 597.8; GPU busy `f` +0.05 % [IQR −0.26, +0.21],
`=1` −0.7 % (Mcycles −0.8 %). `f` stays in `=1`: it only removes barriers; on the M5 Max it is time-neutral,
and the Mac mini's paired Mcycles for it were −0.35 %.

### Conformance

With `M4DX_BARRIER_RELAX=1` exported for everything (bottle m4dx-conf-m, PE DLLs reinstalled from this tree):
- `tools/run-tests.sh`: 85/85 pass (including the new `*-relax` checks and copysynctest scenario E).
- vkd3d-proton: **562/599**, as the baseline (cfd.csv, 562); the only per-test differences are the known
  timeout flakes (test_device_factory, test_device_factory_create_device timed out; test_sdk_configuration1 and
  test_sdk_configuration_set_sdk_path, which timed out in the baseline, passed).
- copysynctest 5× each with `=0`, `=1`, `=c`: all pass. Its passlog shows scenario E exercising the rule: the
  X→Y copy after the zeros→readback copy skips its encoder barrier (`tes`), the Y→readback copy, which reads Y
  and overwrites the zeros, keeps it (`te`).

## Risks

- `c` trusts the copy operands: a copy must touch only its (resource, range). Every copy path that goes through
  a kernel, a staging buffer or a timestamp resolve uses `transfer_encoder` (unknown operands) and keeps the
  barrier. Two *different* placed resources aliasing the same memory, written by copies in one run without an
  aliasing barrier between them, would race (D3D12 requires the aliasing barrier; any NULL barrier ends a run).
- `q` relies on a queue barrier ordering every later command of its encoder for its stages (the semantics M4DX
  already depends on). If mid-encoder queue barriers were not honoured at all, the dropped ones did nothing
  either.
- `f` relies on producer barriers making later work wait transitively (the same chain `Sync` already uses for
  D3D12 barriers) and on the pass having drawn after its start barrier.
- The M5 Max timing does not predict Apple8: the M2 Pro may gain from `q`/`f` where the M5 Max shows nothing, and
  `c` may be worth less where blits overlap less.

## Apple8 live (M2 Pro 16-core GPU, macOS 27.0.1, CrossOver 26.3, 2026-12-11)

- **Hellblade** (hb5o.sh, run-20261211-195153, b331e2f, 1814x1178, untraced standing window, B R R B R B; B = off,
  R = `=1`): B 80.3 fps (80.2, 80.3, 80.8), HUD GPU 12.36 ms, 17.25 Mcycles/frame; R 84.8 fps (84.8, 84.2, 84.9),
  11.74 ms, 16.41 Mcycles/frame: **+5.6 % fps, -0.62 ms GPU (-5.0 %), -4.9 % cycles**. Every R run beat every B run.
- **HZD** (live9.sh, run-20261211-214938, M X X M, X = `=1`): speed M 49.8 fps / 20.29 ms / 20.48 Mcycles,
  X 49.6 fps / 20.41 ms / 20.18 Mcycles: neutral. Popcheck: every run minor, 0 major events; no stutter >= 50 ms.
- **HZD on the Mac mini** (M4, Apple9, macOS 27.0.1, 38c0fb4): `=1` and `q`-only series, 0 popscan majors that weren't
  eye-checked as scene (smoke plume, ground fade).
