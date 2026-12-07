<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Lossless texture compression and MTLTextureUsage (2026-12-06)

Machine for every number: M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3.

**Question.** `TexShape::descriptor` (src/unix/src/device.rs) sets `MTLTextureUsagePixelFormatView` (PFV) on every
texture and `ShaderWrite` (SW) on every UNORDERED_ACCESS one. Does that cost Apple's lossless framebuffer
compression, and how much bandwidth?

## What Apple documents

- *Optimizing texture data* (developer.apple.com/documentation/metal/optimizing-texture-data), "Lossless
  compression": on Apple5+ GPUs Metal *attempts* lossless compression when the format isn't block-compressed
  (PVRTC/ASTC/BC), **usage doesn't include `unknown`, `shaderWrite` or `pixelFormatView`**, and the texture isn't
  backed by an MTLBuffer. Private textures and render targets are optimised by default.
- `MTLTextureUsage.pixelFormatView` (…/mtltextureusage/pixelformatview): "Don't set this option if your texture
  view only converts between linear space and sRGB", and "In iOS devices with GPU family 5 and later, Metal
  doesn't apply lossless compression to the given texture if you set this option."
- `makeTextureView(pixelFormat:)`: "Some format reinterpretations require you to create the source texture with a
  special usage flag. Set that flag only when necessary, as it can affect performance."
- MTLTexture.h (SDK 27.2) on `compressionType`: lossy compression can't be combined with PFV, SW or ShaderAtomic.

What the validation layer accepts without PFV (`bench/texcompbench probe`, `MTL_DEBUG_LAYER=1`):
RGBA8Unorm↔RGBA8Unorm_sRGB, BGRA8Unorm↔BGRA8Unorm_sRGB, BC1/BC7↔sRGB: accepted. Everything else needs PFV:
RGBA8Unorm→BGRA8Unorm_sRGB (the doc's own example, rejected: component order changes), RGBA8Unorm→RGBA8Uint/
R32Uint, R32Float→R32Uint, RGBA16Float→RGBA16Uint, **Depth32Float_Stencil8→X32_Stencil8** (stencil SRVs).
Texture-to-texture *copies* between formats of one size class (RGBA8Unorm→RGBA8Uint, RGBA16Float→RGBA16Uint)
are accepted without PFV on either side and arrive bit-exact from a compressed source.

## Bench: what PFV and SW cost on M5 Max

`bench/texcompbench.m` (results: bench/results/m5max-2026-12-06-texcompbench-{4k,1728}.txt). Per format ×
contents × usage, a fullscreen *write* pass into the target and a *read* pass (each output pixel reads a 4×4
block, so every texel once), each its own commit, GPU time from MTL4CommitFeedback, usages interleaved per rep,
200 reps. Contents: a smooth gradient (like a lit frame), noise (incompressible: the control), flat.

3840×2160, GPU clock over the run 1452 MHz (median GPU time vs RT|Read):

| format | contents | +PFV write | +PFV read | +SW write | +SW read |
|---|---|---|---|---|---|
| RGBA8 | gradient | +3 % | **+33 %** | 0 % | 0 % |
| RGBA8 | flat | +37 % | +34 % | 0 % | 0 % |
| RGBA8 | noise | 0 % | **−18 %** | 0 % | 0 % |
| RGBA16F | gradient | **+160 %** | **+109 %** | 0 % | 0 % |
| RGBA16F | flat | +122 % | +118 % | 0 % | 0 % |
| RGBA16F | noise | +18 % | +13 % | 0 % | 0 % |
| RG11B10F | gradient | +1 % | +33 % | 0 % | 0 % |
| RG11B10F | noise | +9 % | −9 % | 0 % | 0 % |
| D32F | all | ±0.3 % | ≤ +2 % | ±0.3 % | ≤ +1.4 % |

At HZD's size (1728×1117, 1603 MHz) the 15 MB targets mostly stay in the system-level cache between the write
and the read pass, so RGBA16F reads barely move (+0.6 % gradient) while RGBA16F gradient writes are +82 %, and
RGBA8/RG11B10F reads stay +27 %. (A first run before the battery episode gave the same picture.)

- **PFV turns compression off for colour formats on this GPU** (macOS too, not only "iOS GPU family 5"):
  `heapTextureSizeAndAlign` drops by the metadata (RGBA8 4K: 33,947,648 → 33,423,360 bytes) and compressible
  contents cost 25-160 % more GPU time to write or read.
- **ShaderWrite does not** on M5 Max (contrary to the article): same size, same times. `texcompbench rw` (compute
  writes of every texel, a checkerboard, read-modify-write and scattered writes into rendered RT|Read|SW
  textures, 4 formats × 3 threadgroup shapes × 10 trials) matched the uncompressed twin byte for byte every time
  (bench/results/m5max-2026-12-06-texcompbench-rw.txt).
- Depth32Float is unaffected by either flag.
- Incompressible data reads *faster* uncompressed (RGBA8 noise −18 %, RGBA16F noise at 1728: −39 %): compression
  is not free when it can't compress.
- An sRGB view of a texture without PFV keeps compression (row "srgbview" in the results: same times as RT|Read).

## Census: which HZD textures need PFV (hzd4)

`tools/replay/texview_census.py` (texture creation, every SRV/UAV view, RTV/DSV formats bound, clears, resolves,
copies between formats in the window). 8,859 textures live:

| kind | resource format | views in another Metal format | count | MiB (mip 0) |
|---|---|---|---|---|
| render target (+UAV) | typed | none | 140 | 199 |
| UAV only | typed | none | 184 | 23 |
| depth | typeless | stencil view (X32_Stencil8) | 4 | 20 |
| depth | typeless | none | 23 | 90 |
| copy-written ("static") | typed | none | 8,505 (7,738 BC) | 11,602 |
| static | typeless | other | 2 | <0.1 |

- **Every render target and UAV texture is fully typed and never viewed in another format** (largest: 76
  R16G16B16A16_FLOAT RT+UAV, 107 MiB; 21 R32_TYPELESS depth; 9 R10G10B10A2; 4 R8G8B8A8_UNORM_SRGB). Only the
  4 R32G8X24_TYPELESS depth textures are viewed in another format (stencil SRVs).
- No ClearUnorderedAccessViewUint through a packed alias (the one internal reinterpretation M4DX makes on UAVs).
- 320 textures have ALLOW_UNORDERED_ACCESS, 279 of them (162 MiB) never enter a UAV state or get a UAV clear in the
  window (mostly 161 small R32_FLOAT UAVs and 67 RGBA16F RT+UAV). Irrelevant here: SW doesn't cost compression.
- 129 of the 140 render targets are **placed** (in heaps), 11 committed.

## M4DX_TEX_USAGE_NARROW=1/2 (opt-in, off by default; level 1 is safe on HZD but gains nothing)

> **Renumbered by research/fix_pfv.md (branch fix-pfv, supersedes #254).** The levels below are #254's. Now:
> `1` = fully typed RT/DSV-only textures whose family no allowed view reinterprets (new, the safe level), `2` = this
> section's level 1, `3` = this section's level 2 (misrenders HZD).

Levels (2026-12-07): **1** narrows render-target-only and UAV-only colour textures, but keeps PFV on textures that
are both RENDER_TARGET and UNORDERED_ACCESS. **2** narrows those too (this was `=1` in the first version and is
the variant timed and broken below). The rest of this section applies to both levels.

What it does (`formats::needs_format_view`, `TexShape::descriptor`): render-target or UAV colour textures get PFV
only when their DXGI format is TYPELESS with members that differ by more than sRGB. Depth formats keep it (stencil
views need it; depth compression doesn't care), and so do copy-written textures (99 % of HZD's are BC, which Metal
never compresses, and narrowing them would change the heap size of placed textures for nothing). ShaderWrite is
untouched (D3D12 may bind any UNORDERED_ACCESS resource as a UAV at any time, and on M5 Max it costs nothing).
Off: byte-identical to main (images vs main: worst 0.006 %, the replay's usual noise).

Why that is enough by D3D12's rules: views of a fully typed resource must use its own format, except casting
features M4DX doesn't expose (`CastingFullyTypedFormatSupported` = 0, `RelaxedFormatCasting` = 0, no
CreateCommittedResource3/castable formats). The sRGB RTVs DXGI allows on UNORM back buffers need no PFV. Fail-safe
paths for what's left:
- `device::reinterpret_check`: a view (SRV/UAV, or a cached RTV view) that reinterprets a texture without PFV
  (invalid D3D12) logs once and is still created (Metal creates it; the data may read wrong if compressed).
- ClearUnorderedAccessViewUint on R16F/RG16F/RGBA16F/R11G11B10F/RGB9E5 UAVs (M4DX writes the packed texel through a
  R16Uint/R32Uint/RG32Uint alias view): without PFV, `Encoder::clear_uav_staged` fills one slice of the rect in a
  scratch buffer with the buffer clear kernel and copies it into every cleared slice (buffer→texture copies write
  bytes as they are: bit-exact without any view). Not hit on HZD; covered by vkd3d's clear_uav tests (below).
- Texture-to-texture copies between two formats where either side lacks PFV stage through a buffer (raw bytes,
  as before); a copy between different texel sizes (invalid D3D12) is dropped. Metal's own copy is bit-exact for
  same-layout pairs (RGBA8Unorm→RGBA8Uint, RGBA16Float→RGBA16Uint, probe) but reads compressed data wrong across
  layouts: the first vkd3d run with the flag failed test_copy_texture_mismatch_format (RGBA16F→RGBA8 CopyResource:
  `#ffff00ff` instead of either accepted value).
- R9G9B9E5 UAVs keep PFV: the buffer-staged uint clear came out shifted 4 bits for that format (vkd3d
  test_clear_unordered_access_view_image test 21, 0xc04010 for 0x200c0401); R16F/RG16F/RGBA16F/R11G11B10F are fine.

### Replay A/B needs `--dealias-rt`

Compression adds metadata, so a texture without PFV is *larger* (`heapTextureSizeAndAlign`: RGBA16F 1728×1117
15,613,952 vs 15,482,880 bytes). A capture bakes in the application's placements (computed from the capturing
build's ALLOCATION_INFO), so replaying a narrow build places textures over their neighbours: failed creations and
corrupted frames. `m4dx-replay --dealias-rt` (new, evaluation only) creates every placed colour RT/UAV texture as a
committed texture and, at window start, copies its contents from the heap through an alias in the capturing
build's layout (PFV usage). Both arms of an A/B must use it. Flag off with `--dealias-rt` vs main without it:
images worst 0.009 % (noise), so de-aliasing itself changes nothing visible on hzd4 (129 textures made committed).

### Results (hzd4, `--uav-barriers`, M4DX_RR_NARROW=1 M4DX_TS_MODE=cpu, M4DX_STATS=1 M4DX_STATS_GPUFREQ=1)

ABBA, 8 rounds, `--no-images --dealias-rt` both arms, same binary, quiet machine (no vkd3d), medians of per-frame
GPU busy over frames 5-59:

| arm | n | GPU busy ms [min-max] | vs off | paired median | MHz |
|---|---|---|---|---|---|
| off | 8 | 4.927 [4.818-5.098] | | | 1608 |
| narrow everything (now level 2) | 7 (1 dropped, clock) | 4.807 [4.753-4.908] | **−2.0 %** | −1.8 % (6/7 faster) | 1608 |

Levels, 2026-12-07 (commit 5c52633): ABBA, 8 rounds × 3 arms (order rotated, reversed on odd rounds),
`--no-images --dealias-rt`, same binary, no vkd3d during 23 of 24 runs (1 during l2 round 0), no rounds dropped:

| arm | n | GPU busy ms [min-max] | vs off | paired median | MHz |
|---|---|---|---|---|---|
| off | 8 | 4.819 [4.807-4.825] | | | 1604 |
| `M4DX_TEX_USAGE_NARROW=1` | 8 | 4.822 [4.795-4.851] | +0.06 % | +0.03 % (4/8 faster) | 1605 |
| `M4DX_TEX_USAGE_NARROW=2` | 8 | 4.753 [4.738-4.827] | **−1.4 %** | −1.4 % (7/8 faster) | 1604 |

**The whole gain is in the RT|UAV textures** (76 RGBA16F RT+UAV, the largest group in the census). Level 1, which
keeps them uncompressed, is within noise of off. Level 2 reproduces the gain (−1.4 % here, −2.0 % in the first
run, which had a slower and noisier off arm).

Images, `--dealias-rt`, vs flag off with `--dealias-rt`: level 1, three runs: worst 0.0074 %, 0.0087 %, 0.0072 %
(identical: replay noise). Level 2, one run: 32 of 60 frames over 1 %, worst 76 % (still broken, as below).

**Images: broken.** With the flag, 30-45 of 60 frames differ in 20-76 % of pixels (a green cast over a large
screen region, in streaks of 2-5 frames, which frames varies from run to run). Not fixed by `M4DX_BARRIERS=always`,
`M4DX_SYNC=1`, `M4DX_DISCARD=0` or `M4DX_DISCARD_FORCE_LOAD=1`, so it's neither a missing barrier, a cross-queue race
nor a DontCare load. Bisected (debug filter, not committed) to **one texture**: a 320×200 R16G16B16A16_FLOAT
RENDER_TARGET|UNORDERED_ACCESS texture, single mip, placed at offset 0 of its heap (capture seq 14730). Narrowing
every other texture (all other RGBA16F RT+UAV ones, all RT-only, all UAV-only) leaves the images identical. Its
per-frame pattern: transitioned RT→SRV at the start of the frame (read with last frame's contents: a history
texture), later `SetRenderTargets` on it while still in the SRV state, then SRV→RT, one 4-vertex fullscreen draw,
RT→SRV; never in a UAV state in the window. A scan of the descriptor tables bound by the draws that render to it
(capture walk, not committed) finds the texture itself as SRV t2 of that fullscreen draw's pixel shader: the draw
samples the target it renders to. That works on uncompressed memory and races when the target is compressed. One
gap: `texcompbench fb` (a pass sampling its own attachment) behaves the same compressed or not, so the exact
condition (sample pattern, tile size, format) that makes the race visible isn't pinned down.

Level 2 is not shippable as is, and level 1 is safe but useless on HZD. RT|UAV isn't the creation-time signal:
it covers the broken texture, but also the 76 RGBA16F RT+UAV textures that hold the gain. What could work, in order:
(a) detect the feedback pattern at bind time (a draw whose descriptor tables reference one of its own colour
attachments) and recreate or keep that texture with PFV. That needs a texture swap or a per-resource decision
before the first frame, so it's hard after creation. (b) A per-game allowlist or denylist by size and format, e.g.
narrow RT|UAV except 320×200. That is fragile, and only for an HZD profile. (c) Narrow only RT|UAV textures that
are never in SRV and RT state in the same frame, decided on a second session from a cache. The 1.4-2 % (and more
at higher resolutions: RGBA16F writes are +82-160 % uncompressed) is still worth it. Needs an M2 Pro/M4 A/B too: older GPUs may treat ShaderWrite as
the article says (no compression with SW), which would shrink the gain to RT-only textures.

### Conformance with the flag on (own bottle, merged with origin/main 32ab3d4; run as the old `=1`, now level 2)

`tools/run-tests.sh`: 42/42 PASS with and without the flag. Full Mac vkd3d-proton suite with
`M4DX_TEX_USAGE_NARROW=1` (`-j 6`): **563 pass / 29 fail / 4 crash / 3 timeout of 599** vs pm/m166-off.csv 561; the
only differences are the known flakes (sdk_configuration_creation and sdk_configuration_set_sdk_path pass,
root_signature_embedded crash → timeout). The first run (before the two fixes above) had 560 with
test_clear_unordered_access_view_image and test_copy_texture_mismatch_format failing.
