<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# M4DX_RT_COMPRESS: compressed RT+UAV textures where ShaderWrite turns compression off (2026-12-08)

Branch `rt-compress` (on main b94b8c4). Opt-in, off by default. Code: `src/unix/src/rtc.rs` (module doc is the
reference), hooks in device.rs, lib.rs (view_create, allocation_info), queue.rs (`rtc_barrier`, `rtc_feedback`, UAV
clears), pipeline.rs (`rtc_ps`). Probe: `bench/rtcprobe.m`.

Machines: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3** (everything measured here). The speed target is the
**M2 Pro (Apple8)**, and the M4 (Apple9) has the same problem (Mac mini session, texcompbench: ShaderWrite turns
compression off there too, +100-280 % per pass).

## Problem

- On Apple8/Apple9, `MTLTextureUsageShaderWrite` turns lossless compression off, like PixelFormatView (PFV)
  does (research/fix_pfv.md, M2 Pro `texcompbench`). On the M5 Max only PFV does.
- M4DX creates every D3D12 texture with ALLOW_UNORDERED_ACCESS with ShaderWrite, because D3D12 may bind it as a
  UAV at any time. HZD has 136 RENDER_TARGET|UNORDERED_ACCESS textures (76 RGBA16F, +147 % per write pass
  uncompressed on the M2 Pro).
- hzd4 census (`rtuav.py`-style walk of the capture): only **19 of the 136 ever enter UNORDERED_ACCESS** in 60 frames,
  and those do it every frame (one 256x256x6 7-mip cube per subresource, 42 transitions a frame each).

## Options considered

| option | correct? | cost | verdict |
|---|---|---|---|
| (a) only: compressed texture + ShaderWrite twin, copy in/out at every UAV transition | yes (D3D12 allows UAV access only in the UAV state, except simultaneous-access resources) | the 19 UAV users would copy 2x per transition, ~250 copies + full barriers per frame in HZD | fallback only |
| (b) only: profile of which textures become UAVs | no on a misprediction (a UAV write into a texture without ShaderWrite) | none | needs (a) |
| (b) + (a) as the fallback | yes | first session: nothing changes; later: copies only on mispredictions | **chosen** |
| (c) recompress/decompress in place | no Metal mechanism: the usage fixes the layout at creation (heap size differs), `optimizeContentsForGPUAccess` only works within the usage | | n/a |
| render feedback through the twin (redirect RTVs) | possible | copies every frame for those textures, much more encoder complexity | not done (see risks) |

What makes (b) hard is not UAVs but **feedback**: compressing HZD's 320x200 RGBA16F history target (sampled by the
draw that renders into it) misrenders (research/tex_compression.md, #254 level 2). The profile records that too.

## Design (details in rtc.rs)

- **Gate.** `M4DX_RT_COMPRESS=1` turns on only where a heapTextureSizeAndAlign probe at the first texture creation
  shows ShaderWrite changes RGBA16F's layout (Apple8/Apple9 yes, M5 Max no). `=2` forces it on (testing on the
  M5 Max, where the dropped PFV is what makes the difference); `=3` also ignores the profile (every candidate is
  compressed: stress test of the twin path). Unset/0: off.
- **Candidates.** Fully typed 2D colour RT+UAV textures, single-sampled, not ALLOW_SIMULTANEOUS_ACCESS (new wire
  flag M4DX_TEXTURE_SIMULTANEOUS), not CPU-visible, not R9G9B9E5/R32 integer, whose format family no view can
  reinterpret.
- **Profile.** Per candidate, keyed by shape and creation ordinal among candidates of that shape: seen / used as a
  UAV (transition into or out of UNORDERED_ACCESS, or a UAV clear) / feedback target (a draw whose pixel shader's
  SRV/UAV bindings hold a view of a texture it renders to that overlaps the bound mip and layers; unresolvable
  bindings count; checked on the first 4096 draws into each candidate). A candidate is created
  compressed (no ShaderWrite, no PFV) only if a previous session saw it and it was neither. The file is
  `M4DX_RT_COMPRESS_PROFILE` or `~/Library/Caches/M4DX/rtc/<exe>.txt`, text, written atomically (at a change of
  a UAV/feedback bit, and at most once a second for new entries).
- **Twin (misprediction fallback).** A compressed texture gets a committed ShaderWrite twin (today's usage) on its
  first UAV view (new `m4dx_view_create_params.uav`, set by CreateUnorderedAccessView; the PE side no longer
  shares one view between an SRV and a UAV) or UAV transition. UAV views point at the twin. A transition into
  UNORDERED_ACCESS copies the subresource texture → twin, one out of it copies it back, as M4DX's own work with a
  full barrier on both sides. The barrier record now carries the subresource and split flags
  (`m4dx_cmd_barrier_ext`, 32-byte records; older captures' 24-byte records mean "all"); BEGIN_ONLY copies nothing.
  UAV clears through a packed alias use the twin.
- **Placement.** GetResourceAllocationInfo reports the larger of the two layouts for candidates (compressed RGBA16F
  1280x800: 8,257,536 vs 8,192,000 bytes on the M5 Max), so either fits where the app places it.

## Results (M5 Max, `M4DX_RT_COMPRESS=2`)

`bench/rtcprobe` (rtcprobe on Apple M5 Max): RT|Read and +ShaderWrite have the same size (1280x800 RGBA16F
8,257,536/2048), +PFV is smaller (8,192,000/128): compression is lost only to PFV here, as expected. The twin round
trip (render into a compressed texture, blit to a ShaderWrite twin, compute-modify, blit back, blend on top) is
byte-identical to an uncompressed reference for RGBA16F, RGBA8, RG16F, whole textures and one mip/slice of a
3-mip 2-slice array, 20/20 each. One texture → twin → texture round trip: 0.021 ms at 1280x800, 0.31 ms at 4K.

Replays (`--uav-barriers`, `--dealias-rt` for the flag arms, compare.py worst frame):

| run | hzd4 | hzd3 |
|---|---|---|
| this branch, flag off vs main b94b8c4 | 0.0024 % | |
| learning session (`=2`, empty profile) vs main | | 0.0031 % |
| compressed session (`=2`, learned profile: 107 of 136 compressed) vs flag off `--dealias-rt` | **0.0019 %** | 0.0057 % (vs main) |
| negative control: profile with the history target's feedback bit cleared | **76.4 %** (the known misrender), and the run logs `a draw samples 320x200 dxgi 10 #10 ... (compressed this session: may misrender)` | |

The learned hzd4 profile: 136 RT+UAV textures, 19 used as UAVs (exactly the census's 19), 10 feedback targets
(including the 320x200 #10 history target, capture seq 14730; the others are 1280x800 targets of RGBA16F x2,
RGB10A2 x2, RGBA8, RG16F, RG16Unorm, one 640x400 and one 640x640 RGBA16F, whose own subresource sits in a table
the pixel shader declares; #254 level 2 showed those don't misrender, but nothing tells a declared-unused SRV from
a used one, so they stay uncompressed). A first version keyed feedback by shape and compared whole textures: 14
textures flagged, every same-shape texture excluded; the subresource-exact check frees three mip-chain targets
(render mip N, sample mip N-1). The compressed session made no copies and changed no profile bit (the file is
byte-identical after it). The negative control was run with that first version's profile (same #10 entry).

**M5 Max timing (control, not the target).** hzd4 `--no-images --uav-barriers`, m2ab.sh 10 rounds x 3 arms
(off = this branch `--dealias-rt`; on = `=2` with the learned profile, `--dealias-rt`; main b94b8c4), all rounds
clock-matched (~1600 MHz): GPU busy 4.336 / 4.334 / 4.357 ms, on vs off **+0.04 % [IQR -0.54, +0.34]**, Mcycles
+0.11 %. No GPU change, as expected here: the M5 Max already compresses ShaderWrite textures, and the 107 textures
only lose PFV, which #254's level 3 gain came mostly from the large targets kept uncompressed as feedback targets.
CPU: on vs off +0.14 ms/frame (7.97 -> 8.11 ms) in the replay: the feedback check runs on every draw into a
candidate until its 4096-draw budget is used up, which in a 60-frame window it isn't for most targets. A first
version without the budget cost +0.5 ms/frame. Live, it stops after the first seconds.

What the old captures can't test: hzd3/hzd4 were made before `m4dx_view_create_params.uav`, so their UAV views
can't be told from SRVs. With a learned profile that doesn't matter (every texture that becomes a UAV keeps
ShaderWrite, no UAV view of a compressed texture is ever used), but `=3` or a misprediction on those captures would
write through the texture, not the twin. The twin path is covered by the probe, by the layer tests and the vkd3d
suite with `=3` (below), and needs a new capture for a replay check.

## Risks and what's not covered

- **Ordinal keys.** A texture's identity across sessions is its shape and creation order among same-shape RT+UAV
  candidates. If an app creates them in a different order (threads, resolution changes, streaming), a
  misprediction follows. A UAV misprediction is correct (twin copies, logged, fixed next session); a feedback
  misprediction may misrender until the next session (logged as "may misrender"). HZD creates its targets in one
  burst at load.
- **Twin memory.** Every compressed texture that gets a UAV view gets a twin of the same (uncompressed) size,
  even if it is never used as a UAV (HZD likely creates UAV views of all of them: ~twice the memory of those
  textures). `rtc_twins` in M4DX_STATS counts them. A sparse twin (tiles mapped at the first UAV transition) would
  remove that cost; not done.
- **Heap aliasing** of compressed placed textures in a live game: same open question as fix_pfv level 1 (D3D12
  requires a clear/discard/copy before an aliased RT is used).
- Not covered: 3D, MSAA, typeless, simultaneous-access and depth textures; `M4DX_TEX_USAGE_NARROW=3` together with
  this flag (a twin without PFV would take the staged UAV clear, which writes the texture, not the twin).
- The feedback check uses the pixel shader's declared bindings (M4DX_RR_NARROW's resolver, on by default; with it
  off every draw counts as feedback and nothing gets compressed). A declared but unused SRV of the target, or a
  read of another mip of it, counts as feedback (conservative).

## Conformance (M5 Max, bottle m4dx-test-a1, build 16e4f811cd64)

- `tools/run-tests.sh`: all PASS with the flag off, with `=3` for the whole suite, and the new `rtctest` /
  `rtctest-forced` (`=3`: the 2-mip 2-slice RT+UAV texture is compressed, gets its twin, logs the UAV use, and
  every texel of every subresource is right after per-subresource and whole-texture RT<->UAV round trips).
- Full vkd3d-proton (`-j 6`) vs conf-runs/full-M.csv (main, 560): flag off **561**, `=3` **562** (every candidate
  compressed, all UAV use through twins). The only differences are the known flakes: device_factory*,
  sdk_configuration_creation, fence_signal_ordering_raced_signal (fails in main's run too, passes/fails between
  this branch's two runs).

## M2 Pro recipe (A/B + popcheck)

Build (the M2 Pro's usual setup; replay x86_64 under Rosetta as in fix_pfv.md):

```sh
git fetch origin && git worktree add $M3/rtc origin/rt-compress && cd $M3/rtc && tools/build.sh   # prints the build id
cc -O2 -fobjc-arc -framework Metal -framework Foundation bench/rtcprobe.m -o /tmp/rtcprobe && /tmp/rtcprobe
```

`rtcprobe` must say `ShaderWrite LOSES compression here -> M4DX_RT_COMPRESS=1 is ON` and `PASS` (twin round trips
byte-identical on Apple8).

Replay (hzd4; `R=$M3/rtc/src/unix/target/x86_64-apple-darwin/release/m4dx-replay`, `P=$M3/rtc-hzd4.profile`):

1. Learn (one run, any order, under the GPU lock): `M4DX_RT_COMPRESS=1 M4DX_RT_COMPRESS_PROFILE=$P $R $M3/captures/hzd4 /tmp/rtc-learn --no-images --uav-barriers --dealias-rt`.
   The log must show `ShaderWrite loses lossless compression ... on`; `$P` then has 136 `t` lines, 19 with bit 2
   (UAV), 10 with bit 4 (feedback, including `t 10 320 200 1 1 3 10 5`).
2. Images, one run each, `--uav-barriers --dealias-rt`: flag off vs `M4DX_RT_COMPRESS=1 M4DX_RT_COMPRESS_PROFILE=$P`
   (add `M4DX_RT_COMPRESS_LOG=1` to the flag run: 107 lines `: compressed`, each with the two heap sizes, which must
   differ on Apple8). `tools/replay/compare.py off on` must be at noise level; the log must have no
   `used as a UAV while compressed` and no `may misrender` line.
3. A/B:
   ```sh
   tools/replay/m2ab.sh -c $M3/captures/hzd4 -o $M3/rtc-ab -r 8 \
     -a "off $R -- --dealias-rt" \
     -a "on $R M4DX_RT_COMPRESS=1 M4DX_RT_COMPRESS_PROFILE=$P -- --dealias-rt" \
     -a "main <main b94b8c4 replay>"
   python3 tools/replay/m2ab_agg.py $M3/rtc-ab
   ```
   "on vs off" is the number (same binary, same de-aliased placement; de-aliasing alone costs ~0.4 %).

Live HZD (popcheck, M2 Pro):
- Env: `M4DX_RT_COMPRESS=1 M4DX_RT_COMPRESS_PROFILE=$HOME/Library/Caches/M4DX/rtc/hzd.txt M4DX_STATS=1`.
- Session 1 learns (nothing changes on the GPU): load the popcheck save, play the usual route, quit.
- Session 2+ is the measured one: same route; compare with flag off and with D3DMetal 3.0. In the log: the
  `M4DX_RT_COMPRESS=1: ... loses ... on` line, the profile line (`N textures known (U used as UAVs, F feedback
  targets)`), and no `may misrender` line; `rtc_copies` in the stats lines should stay 0 (non-zero: a misprediction,
  correct but slower, fixed in the next session); `rtc_twins` counts the ShaderWrite twins (memory, see risks).
- Popcheck: the history-target misrender looks like a green cast over large screen regions in streaks of frames.

## Live results (2026-12-08), and default on

`M4DX_RT_COMPRESS` became the default in #292 (Matteo's decision): unset = 1, `=0` turns it off.

### M2 Pro (Apple8)
**Machine:** M2 Pro 16-core GPU (Apple8), 32 GB, macOS 27.0.1, CrossOver 26.3.
**Run:** HZD canyon, 1814×1178, V-sync off, untraced; 3 runs per arm, interleaved; 1391–1398 MHz; run-20261208-185230.
**Build:** rt-compress a541843 = main b94b8c4 + this change.

| arm | fps still | fps still+walk | HUD GPU ms | Mcycles/frame |
|---|---|---|---|---|
| D3DMetal 3.0, Fullscreen (pixel-identical to M4DX Borderless) | 50.1 | 49.2 | 19.91 | — |
| flag off | 47.7 | 47.3 | 21.53 | 21.54 |
| `M4DX_RT_COMPRESS=1` | **50.7** | **49.9** | 20.31 | 20.23 |

- **Speed:** +6.3 % fps vs flag off, −6.1 % Mcycles. Every flag-on run beat every D3DMetal run.
- **Profile:**
  - Session 1 learned 261 textures: 26 used as UAVs, 11 feedback targets.
  - Session 2 found one misprediction (a 904×588 texture used as a UAV), which went through its twin (3 copies) and was learned.
  - Sessions 3–5: stable, with `rtc_copies` 0 and up to 125 twins.
- **Feedback targets found live** (dxgi format, size):
  - format 10: 453×294 (×2, the history target), 907×589, 907×907, 1814×1178 (×2);
  - format 24: 1814×1178 (×2);
  - formats 28, 34, 35: 1814×1178.
- **Popcheck** (popscan at the 2-tile floor): 15 pops, 0 major. D3DMetal 3.0 scored 12–16 at this spot today.
- **Colour check** (run-20261208-192441):
  - flag on vs off, mean per-channel difference within ±0.16 on 0–255, the same as the run-to-run baselines;
  - no green-only shift beyond noise.

### M4 (Apple9)
**Machine:** M4 10-core GPU (Apple9), macOS 27.0.1, CrossOver 26.3.
**Run:** HZD campfire, 1280×720 lowest, Borderless, V-sync on (frame rate capped at 60 Hz, so Mcycles is the metric); 8 min idle before each run.

- **Replay** (m4c1, 6 kept rounds): −3.6 % Mcycles. Images clean: the worst frame differs in 0.0002 % of pixels.
- **Live:** mean Mcycles 16.6 with the flag off vs 15.7 with it on, −5.6 %.
  - One flag-on run overlapped a Spotlight indexing burst and was left out; with it included the gain is −4.4 %.
  - Profile: 261 textures, 25 UAV, 9 feedback; stable across sessions; `rtc_copies` 0 in the speed runs.
- **Popcheck:** 0 major events in every flag-on clip.
- **Colour check:** green excess with the flag on vs off equals the run-to-run noise.

### M5 Max
The device check finds that ShaderWrite keeps compression there, so the default does nothing.

## UE4 shaders without RDEF (2026-12-12)
Hellblade and Returnal strip RDEF from their SM 5.0 shaders, so the feedback check above can't resolve their pixel
shaders' bindings and flags almost every candidate (hb1 6 of 8). `M4DX_DXBC_BINDINGS` (opt-in) reads the bindings
from the declarations instead, and keeps its RT_COMPRESS profile in a separate file (`<exe>.decl.txt`) so the
sticky feedback bits learned without it don't carry over: research/dxbc_bindings.md.

## 2026-12-26: `M4DX_RT_COMPRESS_SELF` decides by itself where to look

`M4DX_RT_COMPRESS_SELF=1` (opt-in) keeps targets compressed that a draw reads while drawing into them, or that become UAVs: such passes draw into a second
texture (the twin) and copy. HZD on the M2 Pro: GPU busy 14.48 -> 13.92 ms, 49.6 -> 51.0 fps (552e033). Hellblade: submit CPU 3.4 -> 4.1 ms per frame, for
nothing: none of its 11 textures is read that way.

- **Cause:** each draw into a compressed target read its descriptors to look for such a read, and descriptor heaps are write-combined, so each read is slow.
- **Rule, no setting per game (Matteo, 2026-12-26):** all draws are checked only for targets marked as read that way, in this session or an earlier one. For the
  others the first 4096 draws of a session are, then one draw in 17, a different one each frame. The first hit marks the target, and that draw is already right.
- **What is left:** a read that begins after a target's first 4096 draws, in a target no session has marked, may misrender for up to 17 frames, once. Main has
  the same gap without `SELF`, until the next session. A texture is never compressed in its first session, which looks for such reads too.
- Whether compression pays is decided per texture too, as before: one that needs its twin in at least one of eight frames that use it stays
  uncompressed for the next eight sessions.
- **Checked:** unit tests of the rule; `rtc_self_read_on_the_gpu` (M5 Max, `M4DX_RT_COMPRESS=2`, 20 runs a case): 0 wrong with the switch in all 11 compressed cases,
  18 of 20 wrong without it in the control; a read that begins late is found and kept. CPU time in Hellblade and HZD: not measured yet.
