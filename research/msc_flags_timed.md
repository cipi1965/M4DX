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

TBD
