<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# MSC compatibility flags, timed on the hzd4 replay (2026-12-06)

Machine for every number: M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3.

**Question.** `msc::compat_flags()` always asks MSC for `BoundsCheck | TextureMinLODClamp | SamplerLODBias |
DisableNanInfOptimization` (mask 525 = 1 | 4 | 8 | 512). research/msc_flags_hzd.md counted AIR instructions offline
(−8.2 % time-weighted with none) but nothing timed it. `M4DX_MSC_FLAGS=<mask>` overrides the set.

**Caches.** Both shader caches key on the flags: `shader_cache::key` (post-rewrite DXIL) and `key_pre`
(pipeline.rs, the application's bytecode) hash `compat_flags()`; the Metal pipeline cache (pso_cache) keys on the
metallib. So every mask gets its own entries and nothing had to be cleared; one image run per mask warmed them
(pipelines on first use are excluded from the replay's timings anyway).

## Results (hzd4, `--uav-barriers`, M4DX_RR_NARROW=1 M4DX_TS_MODE=cpu, M4DX_STATS=1 M4DX_STATS_GPUFREQ=1)

ABBA-rotated, 8 rounds × 6 arms, `--no-images`, quiet machine (no vkd3d during any round), medians of per-frame GPU
busy over frames 5-59; rounds whose GPU clock differed >10 % from the default arm's dropped:

| mask | flags dropped | n | GPU busy ms [min-max] | vs default | paired | faster | MHz | images vs main |
|---|---|---|---|---|---|---|---|---|
| 525 | (default) | 8 | 4.817 [4.790-4.879] | | | | 1602 | |
| 524 | BoundsCheck | 8 | 4.749 [4.727-4.826] | **−1.4 %** | −1.4 % | 8/8 | 1604 | identical (0.006 %) |
| 521 | TextureMinLODClamp | 8 | 4.775 [4.761-5.012] | −0.9 % | −0.9 % | 7/8 | 1603 | identical |
| 517 | SamplerLODBias | 8 | 4.779 [4.741-4.842] | −0.8 % | −0.5 % | 7/8 | 1602 | **2.5 % of pixels differ** |
| 13 | DisableNanInfOptimization | 8 | 4.806 [4.770-4.823] | −0.2 % | −0.2 % | 7/8 | 1604 | identical |
| 0 | all four | 7 (1 dropped) | 4.703 [4.690-4.752] | **−2.4 %** | −2.5 % | 7/7 | 1603 | 2.5 % differ |

Second run, 8 rounds: 520 (BoundsCheck + MinLODClamp dropped) −1.43 % paired (8/8), 4.744 vs 4.812 ms at
1604/1605 MHz, images identical: the MinLODClamp gain doesn't add to BoundsCheck's.

- The offline AIR count's ranking holds (BoundsCheck > MinLOD ≈ LODBias > NaN/Inf), but the time effect is about a
  quarter of the −8 % instruction estimate: no single flag reaches 2 %, all four together 2.4 %.
- SamplerLODBias is required on HZD: 67 of the 183 samplers created before/in the window have a non-zero MipLODBias
  (−5 … +3; −0.5 and −1 the most common; static samplers not counted), and dropping the flag changes 2.5 % of pixels.

## When could a flag be dropped?

- **SamplerLODBias**: only if no sampler (dynamic or static) ever has MipLODBias ≠ 0. Samplers live in shader-
  visible heaps that any pipeline may index, and pipelines are compiled before the samplers they'll meet exist, so
  M4DX can't know per pipeline. Not for HZD (see above). A per-game profile at most.
- **TextureMinLODClamp**: the clamp travels in the SRV descriptor (`texture_descriptor`, relative to the view's
  first mip); the same "compiled before the descriptors exist" problem. Worth ~0.9 % alone and nothing on top of
  dropping BoundsCheck. A per-game opt-in (`M4DX_MSC_FLAGS=521` already does it) if a game is known never to set
  ResourceMinLODClamp; not as a default.
- **BoundsCheck** (1.4 %): D3D12 requires robust buffer access (out-of-range loads return 0, stores are dropped);
  without it an out-of-range access reads or writes other memory. HZD's images don't change on this capture, but
  that's not a proof (and the GPU-side hazard is a fault, not a wrong pixel). Only as an explicit per-game opt-in.
- **DisableNanInfOptimization** (0.2 %): not worth the IEEE deviation.

**Recommendation:** keep the default mask. `M4DX_MSC_FLAGS` already is the opt-in; the only candidate for a
documented HZD profile is 520 (−1.4 %, images identical), and it trades robust buffer access for it, so it needs the
user's call and a popcheck, not a default. No code change.
