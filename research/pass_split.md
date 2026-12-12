<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Why render passes on the same target are split, and two opt-in fixes (2026-12-09)

Question: on Apple GPUs every extra render pass on the same attachments stores and reloads them. On the M2 Pro
(Apple8) D3DMetal 3.0 draws Hellblade's frame-start shadow/depth block in 8 passes, M4DX in 26; one D3DMetal pass
(V 0.56 / F 2.84 ms) becomes 4 M4DX passes. Which splits are avoidable, and can they be avoided safely?

Machine for every number here unless marked: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**. Captures hzd3,
hzd4 (HZD, wire v27/v29, replayed with `--uav-barriers`) and hb1 (Hellblade, wire v32, 60 frames, from the M2 Pro).
Live passlog windows from the M2 Pro: Hellblade (`hbpl/window.passlog`) and Returnal (`retpl/window.passlog`).
Tool: `tools/replay/split_census.py LOG [--frames A-B] [--marker REGEX]` (new). Frames 5-59 of each replay.

## Short answer

- **Hellblade (hb1): 64.0 → 54.0 render passes per frame** with both new flags. Its depth prepass goes from 9
  passes to 4, its 8-target G-buffer from 4 passes to 1. Images bit-identical to main. **GPU busy −5.6 %** on the
  M5 Max.
- **Returnal (ret1): 137.0 → 100.0** (shadow atlas 21.8 → 3 passes, depth prepass 11.4 → 5.7). **GPU busy
  −3.5 %** on the M5 Max.
- **HZD (hzd3/hzd4): 142.5 → 140.5** (G-buffer 5 → 4 passes), GPU busy +0.4 % (noise level). HZD's remaining
  splits are real: a GPU-culling dispatch between passes, or the interleaved shadow maps (reorder class,
  research/pass_merge.md). Images within replay noise.
- On the M5 Max nearly all of the gain comes from the list rule plus DXBC_SCAN (`M4DX_PASS_KEEP=l
  M4DX_DXBC_SCAN=1`); the barrier rule merges a few more passes but gains nothing measurable here. Apple8/9,
  where a split costs more, decide whether the barrier rule pays.
- Two causes dominate the avoidable splits:
  1. **Every SM 5.x (DXBC) shader counts as a UAV writer.** `sig::accesses_uavs` can't read DXBC (no PSV0) and
     says yes; Hellblade and Returnal are UE4 SM5 games, so every draw is `Du ... 1 1 1` (vertex-side UAV writes).
     That refuses list carries (`Kx uav geo=true`) and makes every UAV→X transition end the pass.
     **`M4DX_DXBC_SCAN=1`** reads the SM 4/5 token stream instead: no Hellblade graphics shader declares a UAV.
  2. **A transition that makes vertex-side work wait for fragment work always ends the open pass**
     (`Sync::in_pass`, because Metal doesn't honour Fragment→Vertex between draws of one encoder), even when no
     draw of the pass touches the resource; and **a list of only barriers ends the carried pass** of the list
     before it. **`M4DX_PASS_KEEP=1`** keeps the pass in both cases when it is provably safe.
- **Live passlogs taken with `M4DX_CAPTURE` set are not representative.** With `M4DX_CAPTURE` set,
  `Queue::submit` skips the queue thread (`deferred_submit() && !capture::on()`), so every list is encoded with
  `one_cb = false`: no pass carry across lists, no SyncTail (LIST_CARRY / PRODUCER_NARROW), no chunked encode.
  Both live windows (Hellblade and Returnal, "capture triggered" at their end) have 0 carried passes (`k`) and
  an `E` tail barrier at every list end. If the M2 Pro fps/trace comparisons against D3DMetal ran with
  `M4DX_CAPTURE` set for the whole session, M4DX ran without its queue-mode defaults there.

## 1. Census

Pass end reasons per frame, then the splits where the next pass (`next=` identical attachments, `next~` some
shared) or one of the next five (`later`) uses the same subresource.

| | passes/frame | set_rts | end_of_list | barrier | dispatch | other |
|---|---|---|---|---|---|---|
| hzd4 main | 142.5 | 99.8 | 7.7 | 19.0 | 6.0 | 10.1 |
| hzd3 main | 142.1 | 99.6 | 7.6 | 19.0 | 6.0 | 10.0 |
| hb1 main (replay) | 64.0 | 40.5 | 9.0 | 7.5 | 1.0 | 6.0 |
| Hellblade live, capture armed (M2 Pro) | 63.6 | 40.1 | 9.0 | 7.5 | 1.0 | 6.0 |
| Returnal live, capture armed (M2 Pro) | 135.4 | 62.5 | 43.0 | 12.0 | 5.0 | 12.9 |

### HZD (hzd4; hzd3 the same within 0.1)

Splits of the same target per frame: `barrier next=` 6.0, `dispatch next=` 4.0, `set_rts next~` 5.0,
`set_rts later` 26, `end_of_list later` 5.7.

- **barrier** (the D3D12 barriers right before the end, per frame):
  - 2.0 `VERTEX_AND_CONSTANT_BUFFER → UNORDERED_ACCESS` of another buffer, then nothing but a list boundary
    before the next pass on the same G-buffer: **kept by M4DX_PASS_KEEP** (the later draws only read UAVs).
  - 1.0 `DEPTH_WRITE → DEPTH_READ|NPSR|PSR` of another depth buffer: **kept**.
  - 1.0 `UNORDERED_ACCESS → VCB` in a pass whose draws may write UAVs: must split (an earlier draw may have
    written the buffer that later draws read as vertices; Metal can't order that inside an encoder).
  - 1.0 transition of the pass's own depth buffer to COPY_SOURCE, 2.0 `VCB → UAV` and 1.0 UAV barrier with a
    dispatch before the next pass: real (the GPU-culling dispatches of research/pass_merge.md).
- **end_of_list** (5.7): every one is a carried pass refused by the next list because its first draw targets
  the *other* shadow map (`Kx same=false`): the interleaved 2048² shadow maps (4.6) and one 1280x800 pair (1.0).
- **set_rts**: post-processing ping-pong and mip chains (different subresources, not splits), and the shadow-map
  interleave (3.6 per frame, 2048² A B A B). Reordering those needs a parked pass encoded in a side command
  buffer (the `pass-merge` prototype, research/pass_merge.md); it is correct only because the two maps' passes
  are independent and the separators are UAV barriers that order nothing. Not done here.
- The coordinator's M4 passlog of the `m4c1` capture shows the main 1280x720 depth prepass split 4× (end_of_list,
  barrier, barrier, set_rts). hzd3/hzd4 (1280x800) have no such pattern; the recipe below runs the census on m4c1.

### Hellblade (hb1)

- **end_of_list next= 8.0** per frame, all on 1816x1180: the depth prepass (5) and the 8-target G-buffer (3).
  In the replay every one is carried (`k`) and then:
  - 6.0 ended at the end of a **list that holds only barriers** (UE4's `UAV → VCB` transitions of skinned-vertex
    buffers, or one SRV→UAV, between two lists of draws): `encode_stream_carry` ends the carry at every list end.
  - 2.0 refused by the next list's first draw: `Kx uav geo=true` (the DXBC conservatism above).
  - 1.0 at an ExecuteCommandLists boundary with a fence wait (can't carry).
- **barrier next= 3.0**: 2.0 `RT → NPSR|PSR` and 1.0 `VCB → VCB|NPSR|PSR` of other resources (kept), 1.0
  `UAV → VCB` in the depth prepass (kept once DXBC_SCAN says no draw writes UAVs).
- Live window (capture armed): the same structure, but nothing is carried (`one_cb = false`), so all 8
  `end_of_list` are plain list ends.

### Returnal (ret1, and the live window)

ret1 replay, 137 passes per frame. **end_of_list next= 42.6 per frame**, every one carried and then ended:
- 23.8 by `Kx uav` (the next list's first draw refuses: DXBC conservatism): shadow atlas 15.8, 1068x696 4.7,
  depth prepass 3.3;
- 18.8 at the end of a barrier-only list (`list/call end`): 1068x696 9.1, shadow atlas 5.0, prepass 4.7.
barrier next= 3 (2 RT→SRV, 1 VCB→SRV: keep class; 1 UAV→SRV after UAV-writing draws: split). Every draw is
`Du ... 1 1 1` (DXBC). The live window (capture armed, 135 passes per frame) shows the same 41 list splits, none
carried. With both flags: end_of_list next= 8.6 left, mostly a clear pass (`K`) or a call boundary.

## 2. What changed (both flags off by default; off = main's encoding)

### M4DX_PASS_KEEP=1 (`=b` barrier rule only, `=l` list rule only)

**Barrier rule.** A transition recorded while a render pass is open, that `Sync::in_pass` would end the pass for,
doesn't end it (`Interp::keep_ok`) when no draw of the pass can be on its 'after' side. It stays pending
(`keep_due`) and goes into the pass at the pass's next draw (`Sync::keep_in_pass`, prepare_draw), or when the
next list continues the pass (`adopt_carry`); anything that ends the pass first hands it to the next encoder as
before. Applying it at the barrier instead (the first version) put ~31 in-pass barriers per HZD frame into passes
that ended right after anyway and cost +3.8 % GPU busy on hzd4; lazily it is 2 per frame. Conditions:
- a resource transition (not a UAV or aliasing barrier), not of the pass's attachments;
- neither state COMMON (anything) nor STREAM_OUT (a draw of the pass may write it);
- out of UNORDERED_ACCESS only if no draw of the pass may have written UAVs (`Pipeline::writes_uavs`), since an
  earlier draw could have written the resource. Out of other write states (render target or depth of another
  pass, copy/resolve destination) the writer is an earlier encoder; read → read orders nothing in the pass;
- into UNORDERED_ACCESS: allowed, and `inpass_war` is armed as for M4DX_INPASS_SPLIT, so the first later draw of
  the pass that may write UAVs ends it and waits for the barrier again (earlier draws may have read the resource);
- nothing else pending for render work except other kept transitions, no held UAV barrier (`in_pass_due`),
  default barrier modes, and not where M4DX_INPASS_SPLIT wants a split. A transition that can't be kept after one
  that is pending ends the pass (the next encoder takes both).

It emits a queue barrier for the render stages (ordering the pass's later draws after earlier encoders, as
`Sync::draw` and `carry_in` already do), plus an encoder barrier from Fragment to those stages. Deferred
geometry waits stay deferred: the draws whose vertex-side shaders read the resource take them (`Sync::draw`).
Compute stages stay pending; the pass's producer barrier passes the rest on.

**The encoder barrier is needed, empirically.** Without it, hzd4 differed from main by ~0.04 % of pixels in
every frame (max channel difference 44–55; main vs main 0.001 %). Bisected to one kept `DEPTH_WRITE →
DEPTH_READ|SRV` per frame: a 640x400 depth buffer written by the previous pass, sampled by the 4 draws after the
barrier in a 1280x800 pass whose 2 earlier draws don't touch it. Adding Vertex to the queue barrier's stages didn't
help; enabling M4DX_INPASS_SPLIT didn't either (not a UAV hazard); an encoder barrier Fragment→Fragment (Device
visibility) after the queue barrier made the images match (0.0014 %). So a queue barrier inside a render encoder
orders the work but apparently doesn't make an earlier encoder's depth writes visible to the encoder's later
sampling on its own. Not understood further. It may matter for main's own `carry_in` (queue barriers only at a
continued pass) and `Sync::draw`; no image difference was seen there.

**List rule.** A list of nothing but state, barriers and discards (nothing ended the previous list's carried
pass) hands that pass on to the next list unchanged, its own barriers going into the SyncTail, as if recorded at
the start of the next list: `adopt_carry` applies them there or ends the pass. Only with a tail (queue mode with
the default carries): without one the list's leftover barrier would need an encoder while the pass is open.

### M4DX_DXBC_SCAN=1

`sig::accesses_uavs` / `writes_uavs` read SM 4/5 bytecode (a `SHEX`/`SHDR` part, no `DXIL`/`PSV0`) by walking its
token stream (`dxbc_scan.rs`): UAV declarations (opcodes 156–158) and stores/atomics (164, 166, 168, 169–189).
SM 4/5 has no descriptor-heap indexing, so every UAV a shader uses is declared. An unwalkable stream stays
"unknown = yes". Cross-check on hb1's 378 distinct shaders: all walked cleanly; 28 compute shaders declare and
write UAVs, 0 of 210 pixel, 139 vertex and 1 geometry shaders declare one.

### Logs and tools

`M4DX_PASSLOG`: `kn <why>` (a pass not carried: `can_carry` broken into reasons), `k p` (list rule), `kd` (a
transition kept pending), `kb` (kept transitions applied in the pass), `kw` (inpass_war armed by one).
`tools/replay/split_census.py`. `rrnarrowtest` N6/N7 (the reading pass is already open when the transition is
recorded; pixel- and vertex-shader reads), and run-tests lines for rrnarrowtest and inpasstest with the flag.

## 3. Results

### Pass counts per frame (frames 5–59)

| capture | main | PASS_KEEP | DXBC_SCAN | both | depth prepass | G-buffer |
|---|---|---|---|---|---|---|
| hb1 | 64.0 | 62.0 | 62.0 | **54.0** | 9 → 4 | 4 → 1 |
| ret1 | 137.0 | | | **100.0** | 11.4 → 5.7 | shadow atlas 21.8 → 3.0 |
| hzd4 | 142.5 | 140.5 | 142.5 (HZD is DXIL but for 32 shaders, none with UAVs in VS/PS) | **140.5** | 2 → 2 | 5 → 4 |
| hzd3 | 142.1 | | | **140.1** | | 5 → 4 |

Pass end reasons with both flags: hb1 set_rts 40.5, dispatch 3.5, clear_dsv 2.5, end_of_list 2.0, clear_rtv 2.0,
barrier 2.0, copy_buffer 1.5. hzd4 barrier 19.0 → 11.9, end_of_list 7.7 → 10.8, dispatch 6.0 → 7.9 (kept passes
now end at the next list end or dispatch).

### Images

| | worst frame, % pixels changed |
|---|---|
| hb1 main vs flags off / both on | 0.0000 / 0.0000 (bit-identical) |
| hzd4 main vs flags off; off vs both on; off vs off | 0.0005; 0.0016; 0.0011 |
| hzd3 off vs both on | 0.0012 (lazy build 0.0031) |
| ret1 off vs off; off vs both on (eager / lazy); off vs DXBC_SCAN; off vs PASS_KEEP | 0.65; 0.66 / 0.52; 0.77; 0.57 |

ret1's replay is not deterministic (main vs main 0.65 % from frame 18 on, growing like a temporal effect), so
it can only show that the flags stay inside that noise.

Flag off vs main (passlogs, handles normalised, as multisets): identical render passes, pass ends and D3D12
barriers; only timing-dependent ECL/copy-encoder lines differ (as between two main runs).

### Timing, tests, vkd3d

**Timing** (M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3; `tools/replay/m2ab.sh`, 8 interleaved rounds per
capture, `--no-images`, rounds whose arms' clocks differ > 10 % dropped: none in this series; main d7de0d2;
paired median [IQR] of GPU busy per frame vs main; Mcycles agree within 0.1 %):

| arm | hzd4 | hb1 | ret1 |
|---|---|---|---|
| main (ms/frame) | 4.339 | 4.357 | 8.567 |
| `M4DX_DXBC_SCAN=1` | −0.18 % [−0.20, +0.17] | −0.90 % [−1.05, −0.74] | −2.73 % [−3.13, −2.44] |
| `M4DX_PASS_KEEP=l M4DX_DXBC_SCAN=1` | +0.17 % [+0.08, +0.31] | **−5.56 %** [−5.63, −5.39] | **−3.61 %** [−3.93, −3.24] |
| `M4DX_PASS_KEEP=1 M4DX_DXBC_SCAN=1` | +0.37 % [+0.31, +0.65] | **−5.61 %** [−5.66, −5.30] | **−3.49 %** [−3.91, −2.86] |
| same, barrier rule applied at the barrier (first version) | +3.80 % [+3.55, +4.05] | −5.31 % | −3.22 % |

An earlier series (same machine, eager build, 5 of 8 rounds clock-matched) agreed: hzd4 `PASS_KEEP=1` alone +3.1 %,
hb1 `PASS_KEEP=1` alone +0.3 % (the list rule needs DXBC_SCAN on Hellblade: its carries were refused for
`Kx uav`), flag-off build vs main +0.1–0.4 % (noise). The M5 Max is the GPU where a split costs least
(research/cost_model.md); the coordinator's M2 Pro trace puts one Hellblade split at ~0.25–0.4 ms.

**run-tests and vkd3d** (bottle m4dx-test-a1, final build): tools/run-tests.sh: 70/70 with no flag and 70/70 with
`M4DX_PASS_KEEP=1 M4DX_DXBC_SCAN=1` (both include the new rrnarrowtest N6/N7 and the `-keep` variants of
rrnarrowtest and inpasstest). An earlier run of the first version, while other GPU work ran, had
readbacktest/timestamptest/tsordertest failures with `MTL4CommandQueueErrorDomain error 1` in **both** arms
(different subsets); they didn't recur on a quiet GPU. Full vkd3d-proton with both flags: **564/599** vs the
baseline `conf-runs/rnd.csv` 562; the only differences are the known flakes test_device_factory_create_device
and test_sdk_configuration_set_sdk_path (timeout → pass).

## 4. Risks

- The barrier rule relies on (a) `Pipeline::writes_uavs` being conservative, (b) a queue barrier inside a render
  encoder ordering later draws after earlier encoders (main relies on this too), and (c) the extra encoder barrier
  for visibility, found by image diff, not from a documented Metal rule.
- TBDR cost: a kept barrier makes the rest of the pass wait inside the encoder instead of at a new encoder's start.
  On Apple8/9 a mid-pass Fragment→Vertex queue barrier may stall the tiling of the remaining draws; whether that
  beats a store+reload is what the M2 Pro / M4 A/B must show.
- DXBC_SCAN changes UAV tracking for every SM5 game (UAV barriers stop waiting for vertex/fragment work, carries
  are no longer refused, UAV draws no longer counted). A wrong parse would under-synchronise; the walk refuses
  (unknown = yes) on any malformed instruction length.

## 5. Recipes for the Apple8/9 A/B

See the PR body ("Recipes": exact commands for the Mac mini M4 with the m4c1 capture and live HZD, and the M2 Pro live
Hellblade/HZD).

## 6. Apple8: the barrier rule becomes the default (2026-12-12)

`M4DX_PASS_KEEP` unset now means `1` (both rules); `l` is the old default, `0` the encoding before #297. On 12-09 the
barrier rule measured nothing on Apple8, but that was before #307/#308/#310. Since then fewer other splits hide the
ones it removes, and x-frag measured what a depth reload costs on Apple8.

**Why it pays on Apple8: passbench `keep`** (`bench/passbench.m keep ds --rounds 7`; M2 Pro 16-core GPU, macOS 27.0.1,
AC, 1398 MHz, MTL4). 16 draws on 1816x1180 RG11B10F + D32S8:

| structure | µs |
|---|---|
| one pass | 258.1 |
| 16 passes, load/store | 1590.6 (about 89 µs per split) |
| one pass, 15 in-pass queue + encoder barriers (what `PASS_KEEP=1` emits) | 258.1 |
| one pass, 15 in-pass queue barriers only | 258.1 |
| one pass, 15 in-pass encoder barriers only | 258.1 |

In-pass barriers cost nothing on Apple8 either (the M5 Max also gives 180.9 vs 180.8 µs). Every split the barrier rule
removes saves the reload and store of the attachments.

**Census, hb1** (x-depth `tools/replay/depth_reload.py`, M5 Max replay): 11.0 → 8.0 depth/stencil reloads per frame,
58 → 55 render encoders. The three removed are the prepass split on a UAV→VCB transition and the RT→SRV / VCB→SRV
splits at passes 34–36. The other 8 are real dependencies, or need reordering. ret1: 37.0 → 35.0. hb1 images are
byte-identical.

**Live, M2 Pro 16-core GPU (Apple8), macOS 27.0.1, CrossOver 26.3, untraced, main + #310**:
- Hellblade, hb6 run-20261212-132931, B K K B K B: still 88.0 → 90.2 fps (+2.5 %), walk 88.9 → 90.3, HUD GPU
  11.19 → 11.04 ms, 15.56 → 15.40 Mcycles/frame. For reference, the same build was level with D3DMetal 3.0 (11.06 vs
  11.05 ms, run-20261212-122347).
- HZD, live10 run-20261212-140813 (x-depth 1e85b2e = main + #310 + opt-in QUERY_CAP), B K C C K B:
  - Speed: neutral, HUD GPU 20.77 (B) / 20.73 (K) ms.
  - Popcheck: B 0 major. K: one run 0 major, one run 7 major. That run's frames show a machine walking into the still
    view and attacking, so the events are combat effects, not rendering faults; the other `POPS` run is the companion
    moving. No corruption.

- Returnal, ret4 run-20261212-143915 (x-depth 1e85b2e, save pinned to returnal/save-pristine, a heavier scene of about 26 ms),
  B Q K C C K Q B: HUD GPU median B 26.04 / 26.05 → K 25.87 / 25.60 ms (**−0.31 ms**; both K runs beat both B runs), app fps
  38.75 → 39.25 (+1.3 %). `QUERY_CAP=1024` −0.13 ms and C (both) +0.15 ms are within noise.

**Conformance** (M5 Max, bottle m4dx-conf-m): run-tests 96/96 with the variable unset. The `-keepl` checks run the old
default and `-nokeep` runs `0`. vkd3d-proton 563/599 against #310's 565. The difference:
- `test_device_factory` timed out once and passes 5/5 on rerun.
- `test_vs_instance_input_nonuniform_workarounds` fails with `=l` too, and in earlier runs (#308's relax1/relax2), so
  it is flaky and pre-existing.
