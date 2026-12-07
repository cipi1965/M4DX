<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# fix-pfv: drop PixelFormatView where no view can reinterpret (`M4DX_TEX_USAGE_NARROW=<level>`, 2026-12-07)

Branch `fix-pfv` (on main 98dcb4b). It supersedes #254's code: its levels are renumbered and a new safe level 1
comes first. #254's notes, bench and census come along unchanged (research/tex_compression.md,
research/msc_flags_timed.md, bench/texcompbench.m, tools/replay/texview_census.py).

Machines:
- **M2 Pro 16-core GPU (Apple8), 32 GB, macOS 27.0.1, replay x86_64 under Rosetta**
- **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**

## Summary

- **Apple8 answer: level 1 is correct and as fast as any level there.**
  - On the M2 Pro hzd4 replay it is −0.8 % GPU busy and −0.8 % Mcycles/frame vs flag off, 8 of 8 rounds lower,
    with the clock pinned at 1386 MHz.
  - Images are identical to main on both machines (hzd3 and hzd4).
- **Levels 2 and 3 gain nothing more on Apple8:**
  - level 2 −0.9 %, level 3 −0.7 % vs off;
  - the M2 Pro `texcompbench` shows why: **on Apple8, ShaderWrite turns lossless compression off just like
    PixelFormatView does** (same heap size, same times). Every UAV-capable texture stays uncompressed whatever the
    PFV setting. In HZD that includes all 76 RGBA16F RT+UAV targets, the ones that cost +168 % to write without
    compression.
- **On the M5 Max** (ShaderWrite keeps compression there), level 1 is within noise and level 3 is −2.5 % but
  misrenders, as in #254. Level 2 is −0.9 % vs main (5/5 clock-matched rounds) but only −0.5 % (2/4) vs off.
- **Recommendation.**
  - Level 1 is the safe opt-in: ~0.8 % on Apple8, nothing on the M5 Max for HZD. HZD has only 4 textures that
    qualify: R8G8B8A8_UNORM_SRGB render targets.
  - Default-on is the user's call. It needs a live popcheck on the M2 Pro first: the replay has to de-alias placed
    textures (below), so heap aliasing of compressed textures is untested.
  - To get the RGBA16F gain on Apple8, PFV is not the lever: ShaderWrite would have to go too. ShaderWrite is
    unknowable at creation, but 67 of the 76 RT+UAV RGBA16F textures never enter a UAV state in the window
    (tex_compression.md census).

## Levels (`formats::needs_format_view`)

Off (unset or 0) sets PFV on every texture, byte-identical to main. Each level is a superset of the one below it.

| level | drops PFV on | HZD (hzd4 census) |
|---|---|---|
| 1 (safe) | fully typed RENDER_TARGET or DEPTH_STENCIL textures without UNORDERED_ACCESS, when no view D3D12 allows on them is in another Metal format | 4 RT-only R8G8B8A8_UNORM_SRGB (15.6 MiB) |
| 2 | + UAV-only colour textures: fully typed, or TYPELESS families whose members differ only by sRGB (#254's level 1) | + 184 UAV-only (163 R32_FLOAT, 17 RGBA16F, 2 RG11B10F, 2 R16F) |
| 3 | + RT+UAV textures (#254's level 2). **Misrenders HZD on the M5 Max** | + 136 RT+UAV (76 RGBA16F) |

How level 1 makes sure no differently-typed view is ever needed:
- **The view decision is made per format family at creation** (`formats::family_views_differ`).
  - Every view D3D12 may create on the resource is enumerated:
    - a fully typed colour resource: only its own format. M4DX reports CastingFullyTypedFormatSupported and
      RelaxedFormatCasting as 0 and has no castable-format creation.
    - TYPELESS resources and depth formats: every member of the family.
  - Each one is mapped through `view_format`. PFV is kept if any of them lands on a Metal format other than the
    base, up to sRGB.
  - So a later CreateShaderResourceView in another format of the family keeps working. On D24S8 and D32S8 (typed),
    the X24_G8 and X32_G8X24 stencil SRVs keep PFV.
  - D32_FLOAT and D16_UNORM typed DSVs lose it: their R32_FLOAT and R16_UNORM SRVs read the depth texture as is
    (`view_format`). Depth compression doesn't depend on PFV anyway (texcompbench D32F, both GPUs).
- **Never typeless, never UAV.** Level 1 never touches TYPELESS resources or textures with ALLOW_UNORDERED_ACCESS.
  That excludes HZD's self-sampled 320×200 RGBA16F RT+UAV history target, the texture that breaks level 3.
- **Fail-safes for invalid D3D12** (from #254):
  - `device::reinterpret_check` logs once if a view still reinterprets a texture without PFV;
  - texture copies between two formats where either side lacks PFV stage through a buffer;
  - copies between different texel sizes are dropped.
  - ClearUnorderedAccessViewUint through a packed alias stages through a buffer. It is only reachable at level 2
    and above.
- **`m4dx-replay --dealias-rt`** (from #254) now also covers fully typed DS textures. Narrowed textures are larger,
  so they can't sit at the capture's placements. All arms except main use it.

## M2 Pro replay A/B (the target)

**M2 Pro 16-core GPU (Apple8), 32 GB, macOS 27.0.1, replay x86_64 under Rosetta.**

Setup:
- Capture hzd4 (60 frames). Run with `--no-images --uav-barriers`, `M4DX_STATS=1 M4DX_STATS_GPUFREQ=1`.
- MSC 4.0b3 through `M4DX_MSC_PATH`. dxilconv/dxcompiler from this Mac via `M4DX_DXILCONV_PATH`/`M4DX_DXC_PATH`.
  Shader cache in the run directory.
- Binaries:
  - main 98dcb4b;
  - fix-pfv for l0..l3, with `--dealias-rt`.
- 8 rounds, 5 arms each, order rotated and reversed on odd rounds.
- AC power checked before every run; `gpu.lock` held per round.

What the columns mean:
- Busy is the median per-frame GPU busy over frames 5-59.
- MHz is the gpu_clock of the stats line covering the window.
- Mcycles = busy × MHz.
- Paired deltas use clock-matched rounds (both arms within 10 %); all 8 rounds matched.

| arm | n | GPU busy ms/frame [min-max] | MHz | Mcycles/frame | busy vs main | Mcycles vs main | busy vs off | Mcycles vs off |
|---|---|---|---|---|---|---|---|---|
| main 98dcb4b | 8 | 13.463 [13.426-13.518] | 1386 | 18.662 | | | | |
| off (l0, --dealias-rt) | 8 | 13.512 [13.460-13.569] | 1386 | 18.736 | +0.37 % (2/8 lower) | +0.39 % | | |
| **level 1** | 8 | **13.394** [13.356-13.457] | 1387 | **18.576** | −0.50 % (7/8) | −0.43 % (8/8) | **−0.82 % (8/8)** | **−0.77 % (8/8)** |
| level 2 | 8 | 13.404 [13.339-13.444] | 1387 | 18.591 | −0.60 % (8/8) | −0.53 % (8/8) | −0.92 % (8/8) | −0.92 % (8/8) |
| level 3 | 8 | 13.424 [13.329-13.477] | 1387 | 18.613 | −0.40 % (7/8) | −0.37 % (7/8) | −0.66 % (7/8) | −0.62 % (7/8) |

- The fair comparison is **vs off**: same binary, same de-aliased placement. De-aliasing alone costs +0.4 % here.
  It is replay-only and doesn't exist in a live game.
- Levels 1-3 are within 0.3 % of each other: on Apple8 only level 1's textures actually get compressed (next
  section).

**Images on the M2 Pro** (one image run per arm, `pngdiff`, % of pixels with a channel off by > 8, as compare.py):
- main → off / l1 / l2: worst 0.0018 %;
- main → l3: worst 0.0025 %;
- off → l1 / l2 / l3: worst 0.0006 / 0.0006 / 0.0012 %.

Level 3 is clean on Apple8 because the RT+UAV target it breaks on the M5 Max is never compressed there
(ShaderWrite).

### Why levels 2/3 do nothing more on Apple8: `texcompbench` on the M2 Pro

1728×1117, 40 reps, 1281 MHz (bench/texcompbench.m from #254, built arm64):

| | RT\|Read | +PFV | +SW | +PFV+SW |
|---|---|---|---|---|
| RGBA16F heapTextureSizeAndAlign | 15,613,952 | 15,482,880 | **15,482,880** | 15,482,880 |
| RGBA16F gradient write / read vs RT\|Read | | +168 % / +52 % | **+147 % / +48 %** | +138 % / +49 % |
| RGBA8 gradient write / read | | +10 % / +40 % | +34 % / +43 % | +47 % / +40 % |
| RG11B10F gradient write / read | | +37 % / +38 % | +50 % / +38 % | +59 % / +41 % |
| D32F (size, times) | 8,093,696 | same | same | same |

- On the M5 Max, `+SW` kept the compressed size and times (tex_compression.md). On Apple8 it drops the metadata
  and costs as much as PFV. This is Apple's documented rule ("no shaderWrite or pixelFormatView").
- An sRGB view (`srgbview`) keeps compression on both GPUs.
- `texcompbench fb` (a pass that samples its own RGBA16F attachment) gives the same results compressed or not on
  the M2 Pro, as on the M5 Max.

## M5 Max replay A/B (control)

**M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3.** Same arms and method, 8 rounds, no vkd3d during the
rounds. Clocks were noisy (1079-1606 MHz); paired deltas count only rounds where the two arms are within 10 %.

| arm | n | GPU busy ms/frame [min-max] | MHz median | Mcycles/frame | busy vs main | busy vs off | Mcycles vs off |
|---|---|---|---|---|---|---|---|
| main | 8 | 4.708 [4.624-6.160] | 1556 | 7.334 | | | |
| off | 8 | 4.749 [4.627-6.236] | 1533 | 7.279 | +0.05 % (3/6 lower) | | |
| level 1 | 8 | 4.721 [4.636-6.361] | 1518 | 7.269 | −0.17 % (3/5) | +0.90 % (1/3) | −1.88 % (3/3) |
| level 2 | 8 | 4.676 [4.636-5.108] | 1536 | 7.191 | −0.92 % (5/5) | −0.51 % (2/4) | −0.41 % (2/4) |
| level 3 | 8 | 4.565 [4.517-5.088] | 1578 | 7.185 | −2.47 % (6/6) | −2.10 % (4/4) | −2.91 % (4/4) |

- Level 1 is within noise on the M5 Max: 4 small RGBA8 targets.
- Level 3 reproduces #254's −1.4…−2 %, which comes from the RT+UAV RGBA16F targets.

**Images on the M5 Max** (compare.py / pngdiff, worst frame, `--dealias-rt` arms):

| | hzd3 | hzd4 |
|---|---|---|
| main → off | 0.0026 % | 0.0030 % |
| off → level 1 (2 runs) | 0.0051 %, 0.0025 % | 0.0033 %, 0.0025 % |
| main → level 1 | 0.0032 % | 0.0034 % |
| off → level 2 | 0.0025 % | 0.0029 % |
| main → level 3 | **82.6 %, 36 frames > 1 %** | **72.2 %, 34 frames > 1 %** |

No reinterpretation, alias-clear or copy-fallback log lines appeared in any replay log.

## Conformance (M5 Max, bottle m4dx-test-a2)

- `tools/run-tests.sh`: 49/49 PASS with the flag off, level 1 and level 3.
- Full Mac vkd3d-proton (`-j 6`) vs pm/m166-off.csv (561):
  - flag off: **561** pass;
  - level 3: **563** pass.
  - The only differences are the known flakes: device_factory_creation, sdk_configuration_*,
    root_signature_embedded.
  - Level 3 narrows a superset of level 1 and 2, so it covers their code paths.
  - The env reaches the bottle: a level-3 `test_clear_unordered_access_view_image` logs the buffer-staged uint
    clear and passes.

## Risks and what's next

- **Heap aliasing is untested.** The replay de-aliases every placed RT/UAV/typed-DS texture. In a live game the
  narrowed textures stay placed and get aliased by others. D3D12 requires a Clear, Discard or Copy before an
  aliased RT/DS is used, but whether M4DX's discard handling (DontCare loads) re-initialises compression metadata
  correctly in every case needs a live popcheck on the M2 Pro before anyone defaults level 1 on.
- Level 3 stays experimental: it misrenders HZD on the M5 Max and gains nothing on Apple8.
- The larger Apple8 lever is ShaderWrite, not PFV. HZD's RGBA16F RT+UAV targets pay +147 % per write pass there
  because of SW, and 67 of 76 never become UAVs in the window. Options:
  - a per-resource decision from a cache of a previous session (tex_compression.md option (c));
  - recreating the texture on its first UAV use.

  Both are outside this change.
