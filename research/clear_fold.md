<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Where Hellblade's and Returnal's extra encoders come from, and clear passes folded away: `M4DX_CLEAR_FOLD` (2026-12-09)

Question: on the M2 Pro (Apple8) D3DMetal 3.0 still beats M4DX main 71d8e3d on Unreal Engine games (Hellblade ~92
vs ~70 fps, Returnal 56 vs 43 fps, all GPU-bound). A Metal System Trace of Hellblade (before #298) counted 69
encoders per frame for D3DMetal (55 render + 14 compute) against 120 for M4DX (86 + 34). Which M4DX encoders are
structural extras, why, and which can go?

Machine for every number here unless marked: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**. Captures hb1
(Hellblade, wire v32), ret1 (Returnal, wire v32), hzd4 (HZD, wire v29, replayed with `--uav-barriers`); passlogs of
`m4dx-replay` runs of main 71d8e3d (queue mode, all defaults), frames 5–59.
Tools: `tools/replay/encoder_census.py` (new: encoders per frame by kind, compute-encoder start/end reasons, clear
passes), `split_census.py`, `m2ab.sh`/`m2ab_agg.py`, `compare.py`.

## Short answer

- **Compute encoders are not where the gap is any more.** In queue mode (the default) main opens 9.5 compute
  encoders per Hellblade frame in the passlog, about 12 with the untraced helper encoders (occlusion-query
  `qops`, `query_write`), fewer than D3DMetal's 14. The trace's 34 came from a run that bypassed queue mode
  (below).
- **The extra encoders are clear-only render passes.** Main encodes **9 clear passes per Hellblade frame and 106
  per Returnal frame**, next to 57 and 102 drawing passes:
  - Hellblade: the 8 G-buffer `ClearRenderTargetView`s sit in the list before the G-buffer pass's, so they are
    flushed at the list end as 8 passes of their own (each stores a 1816x1180 target the G-buffer pass then
    loads), plus one stencil-only clear.
  - Returnal: one `ClearRenderTargetView` of a 96-slice 3D RTV (67x38x96 RGBA16F, a froxel volume) becomes 96
    one-slice clear passes (the PE side expands an array/3D RTV's clear into one clear per slice); 5 G-buffer and
    1 depth clear in the list before their pass, as in Hellblade; and 3 more that an ExecuteIndirect flushes.
- **`M4DX_CLEAR_FOLD=1` (opt-in) removes nearly all of them: Hellblade 9 → 1, Returnal 106 → 2 (5 after
  §5's fix), HZD 15.2 → 9.1 clear passes per frame.** Render encoders per frame: Hellblade 66 → 58, Returnal 208 → 104. The G-buffer
  targets are cleared by the G-buffer pass's Clear load actions instead of a store and a reload.
- **Live M2 Pro (§5):** Hellblade +4.6–8.0 % fps; Returnal +14 % fps / −12 % GPU ms but hitches with `=1` only
  (first version); fixed by dropping the ExecuteIndirect rule, live re-run pending.
- **GPU busy on the M5 Max (paired medians, interleaved rounds): Hellblade −3.8 %, Returnal −14.5 %, HZD
  neutral (+0.2 % busy, −0.4 % Mcycles).** Hellblade's gain is the list carry (`l`), Returnal's the batching
  (`b`: the 96 one-slice passes). Images: Hellblade bit-identical to main, HZD within replay noise, Returnal
  within its replay noise.
- Apple8 should gain more: each clear pass of a 1816x1180 target stores 4–8 MB that the next pass loads again, and
  Apple8 has a third of the M5 Max's bandwidth; m3vm4 measured per-encoder overheads several times the M5 Max's.

## 1. Census (main 71d8e3d, per frame, frames 5–59)

### Encoders

| per frame | hb1 | ret1 | hzd4 |
|---|---|---|---|
| drawing render passes (`R`) | 57.0 | 102.0 | 142.5 |
| clear-only passes (`K c`/`K d`) | **9.0** (8 RTV + 1 DSV) | **106.0** (103 + 3) | 15.2 |
| compute encoders in the passlog (`C`, plus the ECL encoder) | 9.5 | 29.2 | 39.3 |
| ... of which ECL-barrier encoders that end empty (`c 0`) | 2.5 | 5.2 | 5.3 |
| compute encoders the passlog doesn't show (`qops`, `query_write`; M4DX_STATS `cenc`) | ~3 | ~5 | |
| carried passes (`k`) | 9.0 | 44.6 | 9.0 |

Compute encoders by what opened them (hb1 / ret1): dispatch 5.25 / 20.0, ExecuteCommandLists barrier (ENC_FOLD)
2.5 / 5.2, buffer copy 1.7 / 3.0, texture→buffer copy 0 / 1.0. Texture copies, buffer→texture copies (240 per
Hellblade frame) and UAV clears already fold into the open encoder (`T` lines: ENC_FOLD).

What ends them (hb1 / ret1): SetRenderTargets (the next draw) 3.0 / 11.0, end of list 4.0 / 14.2, clear 1.5 / 3.0,
timestamp query 1.0 / 1.0. A compute encoder followed directly by another one happens 0 / 3.0 times per frame,
and 2.0 of Returnal's 3.0 have a chunk commit, a fence wait or an ExecuteCommandLists call in between: **ENC_FOLD
leaves almost nothing to fold**. The rest of the compute→compute boundaries are ECL-barrier encoders that end
empty because the call's first list holds only barriers (2.5 / 5.2 per frame); folding those would need the next
list to start with compute work, which it mostly doesn't (it starts with clears or a pass).

### Reconciling with the M2 Pro trace

The trace's 120 encoders (86 render + 34 compute) per Hellblade frame were taken before #298, and the live passlog
windows of that session were recorded with `M4DX_CAPTURE` armed, which bypasses queue mode (research/pass_split.md):
no carries, a tail-barrier encoder (`E`) at every list end (10.5 per frame in `hbpl/window.passlog`), an empty ECL
encoder per call. In that window: 63.6 drawing passes + 9 clear passes, and 7.0 app compute encoders + 10.5 tail
barriers + 1.5 ECL + ~3 query helpers ≈ 22 compute encoders. The trace's remaining difference is presents and
other per-frame work the passlog doesn't log. In queue mode on the replay: 66 render (57 + 9 clears) and ~12
compute encoders. **So against D3DMetal's 55 + 14, what's left is ~11 render passes, 8 of which were clears.**

### Render pass ends (after #298)

hb1: set_rts 40.5, barrier 5.0, dispatch 3.5, clear_dsv 2.5, clear_rtv 2.0, end_of_list 2.0, copy_buffer 1.5.
ret1: set_rts 62.0, end_of_list 10.6, dispatch 9.0, barrier 7.0, clear_rtv 5.0, query 3.4, copy_buffer 2.0,
clear_dsv 2.0, copy_t2b 1.0. Splits of the same target (`split_census.py`): hb1 barrier next= 3.0 (2 RT→SRV and 1
VCB→SRV of other resources, kept by `M4DX_PASS_KEEP=1`'s barrier rule, which gained nothing on Apple8), set_rts
later 12; ret1 end_of_list next= 8.6, set_rts next~ 10, later 17.

## 2. What `M4DX_CLEAR_FOLD` changes (off by default; off = main's encoding)

`M4DX_CLEAR_FOLD=1` turns on both parts; `=b` or `=l` one of them.

**`l`: pending clears go on to the next list.** M4DX already defers a full-view RTV/DSV clear (`pending_clears`)
until something needs it: the next pass binding the view takes it over as its Clear load action (#188), anything
else encodes it as a clear pass of its own (`flush_clears`). The deferral stopped at the end of the list. Now, in
queue mode with a SyncTail, clears still pending at a list's end are handed to the next list of the same
ExecuteCommandLists call (the lists are encoded together, in order, into one command buffer), as if recorded at
its start: barriers on other resources keep them pending as before, the next list's first pass may take them
over, anything else flushes them. The list's own trailing barriers go into the SyncTail as before, so a flushed
clear pass takes them exactly as it would have in the list. Never across a call, a command-buffer chunk or a
helper thread's chunk: the chunked commit (`M4DX_QUEUE_CHUNK`) waits for the next list boundary with nothing
pending, and `plan_chunks` doesn't start a chunk after a list that may end with clears pending.

**`b`: fewer clear passes when a clear does need a pass of its own.**
- `flush_clears` batches: a run of clears of consecutive slices (or depth planes of a 3D texture) of one view with
  one value becomes one layered pass (`renderTargetArrayLength`; the Clear load action clears every layer); other
  clears of views with the same size and sample count share one pass (up to 8 colour attachments, 64 bytes per
  pixel, plus one depth/stencil attachment, one view per texture).
- A pass binding a layered view (`slices > 1`) takes over the clears of all of its slices when they have one
  value, if the pass's layer count is the view's.
- (First version only, removed after the live M2 Pro run, §5: ExecuteIndirect draws kept clears pending like
  draws.)

D3D12 makes this safe: a cleared texture is in RENDER_TARGET or DEPTH_WRITE until a barrier on it, and any barrier
on it flushes its clear; nothing else can read or write it until then. Clears of different subresources are
independent, so their order inside a batch doesn't matter (`pending_clears` keeps one clear per view).

**Logs and stats.** `M4DX_PASSLOG`: `kc <n>` (clears handed to the next list), `K l <tex>:<mip>:<slice>:<fmt>
<w>x<h> n<layers>` (layered clear pass), `K g <n> <w>x<h> ...` (batched clear pass). `M4DX_STATS`:
`clears_carried`, `clears_batched`; `clears_folded` as before.

**Test:** `tests/clearfold` (in run-tests, default, `=1`, and `=1` with one queue thread and a chunk commit after
every list): a 6-slice array and a 6-plane 3D texture cleared through all-slice RTVs, then slices 1–4 through an
RTV of those; colour targets of three formats and a depth buffer of one size plus a target of another size in one
list; clears in three lists of one call, one view cleared twice. Checked texel by texel.

## 3. Results

### Encoders per frame (frames 5–59)

| | hb1 main | hb1 `=1` | ret1 main | ret1 `=1` | hzd4 main | hzd4 `=1` |
|---|---|---|---|---|---|---|
| drawing passes | 57.0 | 57.0 | 102.0 | 102.0 | 142.5 | 142.5 |
| clear passes | 9.0 | **1.0** | 106.0 | **2.0** | 15.2 | **9.1** (5.0 single + 4.1 batched) |
| attachments of drawing passes with a Clear load action | 7.0 | **15.0** | 10.0 | **20.0** | 9.0 | 9.0 |

Hellblade's G-buffer pass now starts with 8 Clear load actions (`c0..c7 ...:CS`); Returnal's 96-slice volume is
cleared by the load action of the pass that renders to it, and its 5-target G-buffer by its pass. HZD's clears are
not followed by a pass on the same view in the next list; they are batched instead.

What's left: one stencil-only DSV clear per frame in both games whose next pass doesn't bind the depth buffer, and in
Returnal a 3072x1024 shadow-atlas depth clear with a dispatch between it and its pass (a dispatch flushes pending
clears; D3D12 state rules would allow keeping it, not done).

### Images

| | worst frame, % pixels changed |
|---|---|
| hb1 main vs `=1`; main vs flag off | 0.0000; 0.0000 (bit-identical) |
| hzd4 main vs `=1`; main vs off; off vs `=1` | 0.0013; 0.0010; 0.0017 |
| ret1 main vs main; main vs off; main vs `=1`; off vs `=1` | 0.68; 0.62; 0.74; 0.73 |

ret1's replay isn't deterministic (temporal effects; differences start at frame 2 and grow in every pair with the
same profile). Flag off vs main (passlogs, handles normalised, as multisets): identical but for the timing-dependent
ECL-barrier encoders, as between two main runs.

### Timing

M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3; `tools/replay/m2ab.sh`, 8 interleaved rounds per capture,
`--no-images` (hzd4 also `--uav-barriers`), `M4DX_STATS_GPUFREQ=1`; rounds whose arms' clocks differ > 10 % dropped
(1 of 8 for hb1 and hzd4, 2 of 8 for ret1); main = 71d8e3d, the flag arms = this branch. Paired median [IQR] of GPU
busy per frame vs main; Mcycles agree within 0.4 %.

| arm | hb1 | ret1 | hzd4 |
|---|---|---|---|
| main (ms/frame) | 4.108 | 8.226 | 4.339 |
| `M4DX_CLEAR_FOLD=1` | **−3.80 %** [−3.91, −3.51] | **−14.53 %** [−15.14, −14.30] | +0.24 % [−0.15, +1.08] (Mcycles −0.39 %) |
| `=b` | +0.23 % [+0.06, +0.26] | −13.67 % [−13.83, −13.51] | |
| `=l` | −3.72 % [−3.82, −3.57] | −0.19 % [−0.41, +0.83] | |

On Hellblade batching alone gains nothing (the 8 G-buffer clears in one pass still store 8 targets the G-buffer
pass loads); handing them to the G-buffer pass removes the stores and the loads. On Returnal the 96 tiny passes
are what costs (−1.2 ms per frame on the M5 Max, ~12 µs per pass); the G-buffer clears it hands on are 5 targets
of 1068x696.

**Layer tests and vkd3d** (bottle m4dx-test-a1): tools/run-tests.sh 73/73 with no flag and 73/73 with
`M4DX_CLEAR_FOLD=1`. Full vkd3d-proton with `M4DX_CLEAR_FOLD=1`: **562/599**, as the baseline
`conf-runs/pkd.csv` (562); the only differences are the known flakes test_sdk_configuration1 (pass → timeout) and
test_sdk_configuration_creation (timeout → pass).

## 4. Risks

- Clears now run later: at the next pass binding the view or the first command that may touch textures, possibly
  in the next list. A barrier on the cleared resource flushes it first; an app that reads or writes a cleared
  texture without one (invalid D3D12) could see the difference. Aliasing barriers name their resources, so an
  aliased placement is covered; a `NULL` aliasing or UAV barrier flushes.
- `l` moves chunk boundaries by a list or so (`plan_chunks`, chunked commits): Hellblade 3.7 → 3.0 commits per frame.
  On the M2 Pro the chunked commits exist to let the GPU start earlier (research: queue-chunked-commit); fewer of
  them could cost there, which the live A/B shows.
- Layered clears of 3D textures rely on layered rendering into 3D textures, which begin_render already uses for
  such views; tests/clearfold checks it on the M5 Max only.

## 5. Live M2 Pro (Apple8) and the ExecuteIndirect rule (2026-12-09 evening)

Coordinator's live runs, M2 Pro 16-core GPU (Apple8), macOS 27.0.1, CrossOver 26.3, build 3441396 (first version):

| Returnal 1814x1178, ret3, 60 s windows | GPU ms | fps | max frame | freezes |
|---|---|---|---|---|
| flag off (6 runs) | 22.9–23.1 | 44 | 41.7 ms | 0 |
| `=1` (3 runs) | 20.2–20.3 | 50 | 75–142 ms, 2–5 hitches/min | 2 of 3 runs |
| `=b` (3 runs) | 20.33–20.44 | 49.9 | 37.5–41.7 ms | 0 |
| `=l` (3 runs) | 22.8–22.9 | | clean | 0 |

Hellblade `=1`: +4.6 % fps standing, +8.0 % walking, −5.2 % Mcycles, 1 % lows like the base.

Only `b` and `l` together hitched. In the ret1 replay the encoding of `=1` differs from `=l` only in the clears
(passlogs as multisets, handles and load actions normalised), and the one thing `=1` does that neither `=b` nor `=l`
does is fold clears handed on from the previous list into passes an ExecuteIndirect opens: Returnal's G-buffer
(5 targets) and depth (depth+stencil) clears are recorded in the list before an ExecuteIndirect G-buffer / depth
pass. With `=l` alone the ExecuteIndirect flushes them as clear passes; with `=b` alone they are flushed at their own
list's end, so the ExecuteIndirect rule never fires. Timestamps land in the same encoders in all four arms, and
nothing in the replay (60 frames, M5 Max) hitches, so the root cause is not established; the replay doesn't cover
the 49–58 s part of the live window where most spikes were. **The ExecuteIndirect rule is removed**: `=1` then flushes
those clears at the ExecuteIndirect as one batched pass (as `=b` does at the list end). ret1 with `=1`: 5 clear
passes per frame (was 2), 12 Clear load actions (was 20); hb1 unchanged (its G-buffer pass starts with a draw, 9 → 1);
hzd4 unchanged (9.1).

After the fix (8772e2d): run-tests 73/73 with `=1`; full vkd3d with `=1` 563/599 (baseline 562; only the known flakes test_sdk_configuration_creation,
test_sdk_configuration_set_sdk_path and test_device_factory_creation differ). Images: hb1 main vs `=1` 0.0000, hzd4 0.0027, ret1 0.71–0.89 (main
vs main 0.58). M5 Max timing vs main: ret1 −15.3 % GPU busy (2 of 4 rounds clock-matched), hb1 −4.9 % (5 of 6).
