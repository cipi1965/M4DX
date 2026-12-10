<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# GPU time per pass on Hellblade and Returnal replays, and PixelFormatView on UE4's sRGB-typeless targets (2026-12-10)

Question: on the M2 Pro (Apple8), D3DMetal 3.0 still beats M4DX main 4d90261 on Unreal Engine games (Hellblade
~92 vs ~71-74 fps, Returnal 56 vs ~50 fps). With today's defaults the pass count is close to D3DMetal's (Hellblade
~58 render + ~12 compute vs 55 + 14), so the gap should be in the cost of the passes themselves. Which passes cost
the most, and what in them is ours?

Machine for every number here unless marked: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**. Captures hb1
(Hellblade, wire v32) and ret1 (Returnal, wire v32), frames 5-59, replayed by `m4dx-replay` built from this branch
(main 4d90261 + passlog/tool changes below).

## Short answer

- **Replays ran with PixelFormatView on every texture.** `m4dx-replay` sets `M4DX_TEX_USAGE_NARROW=0` unless the
  variable is set (research/replay.md: hzd3/hzd4 were captured that way), while every live run since 2026-12-07
  uses level 1. On hb1 that alone is **6.20 → 5.19 ms** channel time per frame in one Metal System Trace each.
  Replay A/Bs of hb1/ret1 should set `M4DX_TEX_USAGE_NARROW=1` (hb1/ret1 replay fine with it; HZD captures need
  `--dealias-rt` too) or they rank passes the live game doesn't have.
- **No dead stores and no needless loads by the passlog's rules** in either game: every stored attachment is
  loaded by a later pass or leaves its write state through a barrier before anything clears or discards it, and
  every Load follows a Store of content that is still wanted. UE4 already clears (or DontCares after
  `DiscardResource`) what it doesn't need, and #299's folded clears took the rest. Depth is stored because both
  games sample it later (SceneDepthZ, shadow maps). Memoryless candidates: none (nothing is pass-local).
- **Most render time is shader time in a few heavy passes:**
  - Hellblade: the 8-target G-buffer (V 229 / F 695 us), the depth prepass (101/165), the 8192x4096 D16 shadow
    atlas (70/168), and full-screen lighting/post passes of 50-215 us each with one draw. A 16x2 RGBA32F pass with
    one draw takes F 209 us (a reduction shader that reads a whole screen per pixel: inherent unless MSC's code is
    worse than D3DMetal's, which the Apple8 trace can tell).
  - Returnal renders at 1068x696 and is vertex-heavy: its two largest passes are V 331/F 226 us (12 draws) and
    V 258/F 118 us (446 draws, depth-only), and the shadow passes are V-bound. A 512x512 pass with one draw spends
    117 us in the vertex stage. Compute-channel work is 2.9 of 8.0 ms per frame.
- **One thing that is ours: PixelFormatView on B8G8R8A8_TYPELESS render targets.** UE4 creates its 8-bit colour
  targets typeless so it can bind sRGB views. Level 1 of `M4DX_TEX_USAGE_NARROW` never narrows TYPELESS resources,
  so these keep PFV, which turns lossless colour compression off (research/tex_compression.md: +33 % on reads of
  RGBA8-class targets on the M5 Max, more on Apple8). Hellblade has 38 such targets (114 MiB), 4 of the 8 G-buffer
  attachments among them; Returnal 23 (49 MiB); HZD none. Their family (B8G8R8A8_UNORM/_SRGB) differs only by
  sRGB, and Metal allows linear↔sRGB views without PFV.
- **`M4DX_TEX_NARROW_SRGB=1` (new, opt-in)** leaves PFV off those (TYPELESS colour RT-only textures whose family
  differs only by sRGB). Images bit-identical; GPU busy on the M5 Max **hb1 −1.38 %** (paired, 7/7 rounds,
  Mcycles −1.38 %), **ret1 RET1_RESULT**. Apple8 should gain more (compression matters more at a third of the
  bandwidth); it needs the M2 Pro live A/B.

## 1. Method: per-encoder GPU time on a replay

Metal 4 has no per-encoder timing in M4DX, and counter-heap timestamps cost too much on Apple8 to leave in, so
this uses Instruments: one `m4dx-replay` run recorded with the Metal System Trace template, with `M4DX_PASSLOG`
set in the same process. `tools/replay/pass_cost.py <trace> <replay out> <passlog>`:

1. cuts frames at the replay's own commits (`gpu.csv`, as `tools/trace/replay_frames.py` does);
2. in each frame matches the trace's render encoders (those with vertex or fragment time), in GPU start order,
   one to one with the passlog's render passes (`R`, and `K c|d|g` clear passes) in submission order; a frame
   whose counts differ is skipped (0 of 55 on hb1 and ret1);
3. per pass position (stable across frames when the frame structure repeats) reports median V/F time and span,
   attachments with format, sample count, load/store, storage mode, compression type and usage (the new `Ra`
   passlog line), draws, end reason, and the shaders drawn with (new `Dp` lines: FNV-1a of the VS/PS bytecode,
   the `M4DX_SHADER_DUMP` names);
4. follows every stored attachment forward (two frames) to its next event: a pass loading it or a barrier out of
   RENDER_TARGET/DEPTH_WRITE is `read`; a clear, a DontCare/Clear load or a discard is `dead` (a store we could
   drop);
5. matches compute-channel encoders to the passlog's `C` lines only in frames where the counts agree (the replay's
   untraced helper encoders usually make them differ: 17/55 frames on hb1, 9/55 on ret1).

New passlog lines (only with `M4DX_PASSLOG`; nothing changes without it): `Ra` after each `R` (per attachment
`samples:storage:compression:usage:WxH`), `Dp <vs> <ps>` when a draw's shaders differ from the previous draw's in
the pass, `Tc <texture> <dxgi> <flags> <usage>` at texture creation, `Tb <bytes> <src storage> <dst storage>
<flags>` per CopyBufferRegion. The recipe for other machines is in §5.

The trace's table of contents (it holds the recording shell's environment) is never exported; only the GPU
interval and submission tables are, by `metal_trace.py`.

## 2. Top render passes (M4DX_TEX_USAGE_NARROW=1, as live)

µs are medians over frames 5-59 of one traced run; the M5 Max's clock moves between frames, so read them as
shares, not absolute costs. `PFV` marks attachments created with PixelFormatView (no lossless compression);
ld/st are MB loaded/stored per pass. All stores are `read` later (§3).

### Hellblade (hb1): 59 render passes, V+F 3.96 ms of 5.19 ms channel time per frame

| pos | size | draws | V | F | ends at | attachments (load/store) | ld/st MB |
|---|---|---|---|---|---|---|---|
| 9 | 1816x1180 | 185 | 229 | 695 | end of list | RG11B10F CS PFV, RGB10A2 CS, BGRA8 CS **PFV**, BGRA8 sRGB CS **PFV**, RG16Unorm CS PFV, BGRA8 CS **PFV**, BGRA8 CS **PFV**, R8 CS, D32FS8 LS (+S8 LS) | 12.9/75.0 |
| 5 | 1816x1180 | 162 | 101 | 165 | end of list | D32FS8 CS (+S8) | 0/12.9 |
| 8 | 8192x4096 | 120 | 70 | 168 | dispatch | D16 CS | 0/67.1 |
| 28 | 1816x1180 | 1 | 6 | 214 | set_rts | RG11B10F LS PFV | 8.6/8.6 |
| 39 | 16x2 | 1 | 6 | 209 | set_rts | RGBA32F LS | 0/0 |
| 26 | 1816x1180 | 1 | 7 | 168 | dispatch | RG11B10F LS PFV, D32FS8 LS | 21.4/21.4 |
| 11 | 1816x1180 | 1 | 9 | 124 | clear_dsv | R8 LS PFV | 2.1/2.1 |
| 3 | 1816x1180 | 7 | 15 | 104 | barrier | D32FS8 CS | 0/12.9 |
| 4 | 1816x1180 | 12 | 20 | 88 | clear_dsv | D32FS8 LS | 12.9/12.9 |
| 17 | 1816x1180 | 8 | 31 | 71 | set_rts | BGRA8 CS **PFV**, D32FS8 LS | 12.9/21.4 |
| 27 | 1816x1180 | 1 | 6 | 76 | set_rts | RGBA16F LS PFV | 17.1/17.1 |
| 34 | 1816x1180 | 1 | 11 | 53 | barrier | RG11B10F LS PFV, D32FS8 LS | 21.4/21.4 |
| 35 | 1816x1180 | 4 | 10 | 48 | barrier | RG11B10F LS PFV, D32FS8 LS | 21.4/21.4 |
| 58 | 1814x1178 | 2 | 8 | 40 | barrier | RGB10A2 CS | 0/8.6 |
| 56 | 908x590 | 1 | 8 | 40 | set_rts | RGBA16F LS | 4.3/4.3 |

Compute (17 matched frames): the frame-start encoder (75 dispatches, 645 us) and a 2-dispatch encoder of 247 us
carry 0.9 of the 1.3 ms compute-channel time.

### Returnal (ret1): 109 render passes, V+F 4.80 ms of 8.05 ms channel time per frame

| pos | size | draws | V | F | ends at | attachments (load/store) | ld/st MB |
|---|---|---|---|---|---|---|---|
| 31 | 1068x696 | 12 | 331 | 226 | end of list | RG16Unorm LS PFV, D32FS8 LS | 7.4/7.4 |
| 15 | 1068x696 | 446 | 258 | 118 | end of list | D32FS8 LS (depth only) | 4.5/4.5 |
| 22 | 1024x1024 | 31 | 150 | 60 | set_rts | D16 CS | 0/2.1 |
| 21 | 3072x1024 | 169 | 154 | 53 | end of list | D16 LS | 6.3/6.3 |
| 23 | 512x512 | 1 | 117 | 65 | dispatch | 2x RGBA16F LS | 4.2/4.2 |
| 24 | 67x38 (3D, froxels) | 8 | 49 | 70 | clear_rtv | 2x RGBA16F LS PFV | 0/0 |
| 32 | 1068x696 | 48 | 55 | 38 | end of list | RG16Unorm LS PFV, D32FS8 LS | 7.4/7.4 |
| 63 | 534x348 | 1 | 11 | 80 | dispatch | RGBA16F LS PFV | 1.5/1.5 |
| 62 | 534x348 | 1 | 4 | 84 | set_rts | RGBA16F LS PFV | 1.5/1.5 |
| 64 | 1068x696 | 1 | 10 | 78 | set_rts | RG11B10F LS PFV | 3.0/3.0 |
| 77 | 1068x696 | 1 | 27 | 52 | set_rts | RG11B10F LS | 3.0/3.0 |
| 30 | 1068x696 | 12 | 46 | 31 | end of list | RG16Unorm CS PFV, D32FS8 LS | 4.5/7.4 |
| 33 | 1068x696 | 1 | 53 | 21 | set_rts | R16Uint LS | 3.0/3.0 |
| 107 | 1814x1178 | 5 | 8 | 65 | barrier | RGB10A2 LS | 8.6/8.6 |
| 76 | 1068x696 | 1 | 20 | 52 | copy_t2b | RG11B10F LS PFV, D32FS8 LS | 7.4/7.4 |

Compute-channel encoders (all frames, by size): ~1.09, 0.72 and 0.57 ms per frame for the three largest; in the
matched frames the first two are a 10-dispatch encoder (one shader x9) and a 4-dispatch one. The 0.57 ms encoder
lines up with a transfer encoder holding one 864-byte CopyBufferRegion (`Tb`), so that match is doubtful: the
compute matching needs the helper encoders in the passlog before it can be trusted on ret1.

## 3. Loads, stores, memoryless

- Stores: 0 dead on either game (pass_cost.py `dead_stores` empty for all 59 + 109 passes). The final 10-bit
  output (`pos 58`/`107`) is `none` only because the replay reads it back outside the stream.
- Loads: every `L` follows a pass that stored content later passes need. The single-draw full-screen passes
  that Load their colour target (Hellblade pos 26-35, Returnal pos 62-77) blend into scene colour; turning those
  loads into DontCare would need the blend state and full coverage, which the passlog doesn't record, and the
  gain would be one 3-21 MB read per pass. Not pursued.
- Memoryless: nothing qualifies; every attachment outlives its pass.
- MSAA: none in either game (all sample counts 1).
- PFV on depth (D32FS8, kept for X32_Stencil8 views) costs nothing: `heapTextureSizeAndAlign` is the same with and
  without it for D32FS8 and D32F (and D32F timings don't move, research/tex_compression.md). Colour formats lose
  131,072 bytes of metadata at 1816x1180 with PFV (compression off), with or without ShaderWrite on the M5 Max.
- RT+UAV targets (RG11B10F scene colour, RG16Unorm, RGBA16F) keep PFV and ShaderWrite on the M5 Max; on Apple8/9
  `M4DX_RT_COMPRESS` (default) compresses those its profile shows never become UAVs.

## 4. M4DX_TEX_NARROW_SRGB (opt-in)

`formats::needs_format_view`: at level 1 (the default), with `M4DX_TEX_NARROW_SRGB=1`, a TYPELESS colour texture
without UNORDERED_ACCESS no longer gets PFV just for being typeless; `family_views_differ` decides, which is false
only for families whose members differ by sRGB alone (B8G8R8A8/X8, BC1/2/3/7). Level 2 already did this as part of
a larger change (UAV-only textures, staged UAV clears); the flag takes only the render-target part. Paths that
depend on PFV already handle textures without it (level 1 made fully typed ones so): sRGB RTVs and SRVs are
views Metal allows without PFV; cross-format texture copies stage through a buffer when either side lacks PFV;
`reinterpret_check` logs any other view.

Placed resources: these textures now report the compressed (larger) layout in GetResourceAllocationInfo, as
level 1's narrowed textures do. A capture taken without the flag has the old placements, so replays of it with
the flag need `--dealias-rt` (hb1/ret1 have no placed RT textures; `--dealias-rt` made 0 committed).

### Results (M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3)

`tools/replay/m2ab.sh`, 8 rounds, arms rotated, `--no-images --dealias-rt`, `M4DX_TEX_USAGE_NARROW=1` in every
arm; `main` = main 4d90261, `off`/`on` = this branch with the flag 0/1. Rounds whose clocks differ >10 % dropped.

| capture | main busy ms | off vs main | on vs main (busy) | on vs main (Mcycles) | rounds |
|---|---|---|---|---|---|
| hb1 | 3.919 (1619 MHz) | +0.07 % | **−1.38 %** [IQR −1.60, −1.26] | −1.38 % | 7/8 |
| ret1 | RET1_ROW |

Images: hb1 bit-identical (60/60 frames, 0.0000 %), ret1 IMG_RET1, hzd4 IMG_HZD (HZD has no typeless colour render
target, so the flag changes nothing there).

## 5. Recipe (any machine)

See `$S/opt/pertime-recipe.txt` (also in the PR): record one replay with Metal System Trace and
`M4DX_PASSLOG=...`, `M4DX_TEX_USAGE_NARROW=1`, then
`tools/replay/pass_cost.py <trace> <out> <passlog> --csv pass.csv`. Compare machines by `pos`.

## Next candidates

1. **Per-pass M2 Pro comparison with D3DMetal 3.0** (Phase C): the heavy passes above are shader-bound, so the
   question is whether the same pass takes longer under M4DX on Apple8; match by pass order/size against the
   live trace. Candidates for codegen overhead that is ours: the 16x2 reduction pass (F 209 us for one draw),
   Returnal's 1-draw 512x512 pass with 117 us of vertex work, and the vertex-heavy depth/shadow passes (MSC
   stage-in vertex fetch).
2. **MSC BoundsCheck** (`M4DX_MSC_FLAGS=524`): −1.4 % on HZD (research/msc_flags_timed.md); not yet timed on UE4.
3. **Compute matching on Returnal**: log the replay's helper encoders (qops, query_write) in the passlog so
   compute encoders match in every frame.
