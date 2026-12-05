<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Pipeline creation and load time in HZD (2026-12-05)

Machine: M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3. Main b163663.

## Live runs (M4DX_STATS, same save, still camera)

Two runs, M4DX's MSC cache warm in one and empty in the other (Metal's own compiler cache warm in both,
as far as we knew). Per 2 s window: `pso_graphics`/`pso_compute`/`msc` are summed wall time per call over
all threads ("call-ms"), so 34,000 ms in a 2 s window means ~17 threads inside PSO creation the whole time.

| | warm MSC cache | empty MSC cache |
|---|---|---|
| PSOs created | 36,434 graphics + 8,746 compute | 36,323 + 8,730 |
| MSC conversions / cache hits | 32 / 81,591 | 16,784 / 64,601 |
| PSO call-ms total (incl. MSC) | 758 s | 588 s (MSC 292 s) |
| call-ms per PSO | gfx 12.7, compute 34 | gfx 10.9, compute 21.9 |
| main menu (t=16-100 s, 120 fps) | 200-500 PSOs / 2 s in the background, 2-7 threads busy | same |
| save load (t=100-124 s) | 2,000-4,000 PSOs / 2 s, ~17 threads busy | same |
| last PSO burst ends | t=124 s | t=122 s |
| gameplay frame pacing from | ~t=150 s | ~t=148 s |
| PSOs during gameplay | none | one burst at t=228 s: 143 PSOs, 18 MSC conversions, max 257 ms per call |

So the MSC cache doesn't change the load time at all; both runs are bound by something else in PSO
creation. The Game Performance traces only hold Metal/display data for the last 0.27 s (warm) and 0.38 s
(cold) of their windows (windowed recording): 18 and 36 frames, no hitch over 2x the median, and no PSO
activity in those windows per the stats. Both logs print `AGX: exceeded compiled variants footprint limit`.

## Offline: m4dx-replay --pso-bench

`m4dx-replay <hzd3> <out> --no-images --pso-bench THREADS[:LIMIT]` creates the 25,330 pipelines that
existed before the capture window (HZD's real PSOs) on THREADS threads and exits. New M4DX_STATS slots split
PSO creation: `shader_rewrite` (DXBC conversion + DXIL rewrites), `msc_cache_load`, `mtl_library`,
`mtl_pipeline` (Metal pipeline state; compiles on a Metal compiler-cache miss), `pso_variant` (depth-format
variants made at draw time), and for the new caches `pso_dedupe`, `pso_archive`, `pso_archive_miss`,
`pso_archive_store`.

Single thread, 358 hzd3 pipelines: Metal compiler cache cold 20 ms per pipeline (19.2 of it
`mtl_pipeline`), warm 0.8 ms (`mtl_pipeline` 0.13, rewrites 0.5).
16 threads, all 25,330, everything warm (main): 2.09 s wall, 0.082 ms per pipeline; call-ms split:
rewrites 19.8 s, `mtl_pipeline` 5.9 s, `mtl_library` 1.9 s, cache reads 1.7 s, of 33 s.

The live warm run made PSOs ~10x slower than this (0.5-1 ms per PSO of wall time during the load with 17
threads, 12.7 ms per call at 2 threads in the menu), so in the game either Metal's compiler cache misses
(one cache for everything under the CrossOver Wine loader: 2.0 GB in 50+ files on this machine) or the game's own load work
starves the PSO threads. The new stats in the live run (`mtl_pipeline` ms per call) tell which.

## What the D3D12 PSOs reduce to

Of HZD's 25,330 PSOs, only 10,480 have distinct Metal descriptors: the rest differ only in state Metal sets
per draw (rasterizer, depth-stencil, depth bias, stencil masks; sample mask lives in the PS). 48,800
shader lookups (two per graphics PSO) go to 16-17k distinct shaders.

## M4DX_PSO_CACHE / M4DX_PSO_ARCHIVE (pso_cache.rs)

- `M4DX_PSO_CACHE=1`: (a) shader_cache keys conversions on the application's bytecode before DXBC
  conversion and the rewrites, so a hit skips those (they ran before every lookup); (b) Metal pipeline
  dedupe: PSOs with equal Metal descriptors share one MTLRenderPipelineState/MTLComputePipelineState
  (weakly held, one creator per key, so concurrent duplicates wait instead of compiling twice).
- `M4DX_PSO_ARCHIVE=1|dir`: plus one MTLBinaryArchive per Metal pipeline (`~/Library/Caches/M4DX/pso`),
  loaded with FailOnBinaryArchiveMiss; written on background threads. 0 misses on the second run, but
  writing costs ~17 ms per pipeline (166 s of background work for 19.7k), ~70 KB per pipeline on disk
  (773 MB for HZD's set), and a hit is slower than a Metal compiler-cache hit (4.2 s vs 2.2 s for the 25k
  set). Only worth turning on if live runs show Metal compiling in warm runs.

## A/B (m4dx-replay --pso-bench 16, all 25,330 HZD PSOs, 4 ABBA rounds, idle GPU)

| | off (main behaviour) | M4DX_PSO_CACHE=1 |
|---|---|---|
| warm caches, wall | median 2.075 s (2.06-2.59) | median 0.965 s (0.953-0.991), -53 % |
| warm, call-ms split | rewrites 20.3 s, mtl_pipeline 6.2 s (25,330 calls), library 2.0, reads 1.8 of 34 s | rewrites 0, mtl_pipeline 4.6 s (10,480 calls), 14,850 dedupe hits, of 15.6 s |
| empty MSC cache, wall (2 runs) | 11.3 / 11.9 s | 11.1 / 11.6 s (bound by MSC: 137-141 s call-ms) |

hzd3 replay images with the cache on (cold and warm): worst frame 0.003 % of pixels changed vs main, same as
main vs main (0.004 %).
