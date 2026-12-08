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
  SRV/UAV bindings resolve to a texture it renders to; unresolvable bindings count). A candidate is created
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
| compressed session (`=2`, learned profile: 103 of 136 compressed) vs flag off `--dealias-rt` | **0.0028 %** | 0.0020 % (vs main) |
| negative control: profile with the history target's feedback bit cleared | **76.4 %** (the known misrender), and the run logs `a draw samples 320x200 dxgi 10 #10 ... (compressed this session: may misrender)` | |

The learned hzd4 profile: 136 RT+UAV textures, 19 used as UAVs (exactly the census's 19), 14 feedback targets
(including the 320x200 #10 history target, capture seq 14730). The compressed session made no copies and changed
no profile bit (the file is byte-identical after it).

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
