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

3840×2160, GPU clock over the run 1382 MHz (median µs; vs RT|Read):

| format | contents | +PFV write | +PFV read | +SW write | +SW read |
|---|---|---|---|---|---|
| RGBA8 | gradient | +4 % | **+33 %** | 0 % | 0 % |
| RGBA8 | flat | +39 % | +34 % | 0 % | 0 % |
| RGBA8 | noise | 0 % | **−18 %** | 0 % | 0 % |
| RGBA16F | gradient | **+160 %** | **+110 %** | 0 % | −1 % |
| RGBA16F | flat | +120 % | +119 % | 0 % | 0 % |
| RGBA16F | noise | +17 % | +15 % | 0 % | +1 % |
| RG11B10F | gradient | +0.5 % | +34 % | 0 % | 0 % |
| RG11B10F | noise | +10 % | −8 % | 0 % | 0 % |
| D32F | all | ±0.5 % | ±2 % | ±0.2 % | ±2 % |

At HZD's size (1728×1117, 1620 MHz) the 15 MB targets mostly stay in the system-level cache between the write and
the read pass, so the read deltas shrink for RGBA16F (+0.5 % gradient) but RGBA8/RG11B10F reads stay +26 %, and
RGBA16F gradient writes are +94 %.

- **PFV turns compression off for colour formats on this GPU** (macOS too, not only "iOS GPU family 5"):
  `heapTextureSizeAndAlign` drops by the metadata (RGBA8 4K: 33,947,648 → 33,423,360 bytes) and compressible
  contents cost 25-160 % more GPU time to write or read.
- **ShaderWrite does not** on M5 Max (contrary to the article): same size, same times. `texcompbench rw` (shader
  writes of every texel, a checkerboard, read-modify-write and scattered writes into rendered RT|Read|SW
  textures, 4 formats × 3 threadgroup shapes × 10 trials) matched the uncompressed twin byte for byte every time.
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

## M4DX_TEX_USAGE_NARROW=1 (opt-in)

TBD
