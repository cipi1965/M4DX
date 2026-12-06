<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Pipeline creation stalls: deferred Metal compiles, a shader memo, archives (2026-12-06)

Machine for every number here: M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3. Branch `pso-async` (main 192c7d4).
Follows `research/pso_creation_hzd.md` (#200/#202: `M4DX_PSO_CACHE` on by default, `M4DX_PSO_ARCHIVE` off).

## Where PSO time goes

`Create*PipelineState` runs everything on the calling thread: checks, DXBC conversion and DXIL rewrites (skipped on
an `M4DX_PSO_CACHE` hit), MSC or its disk cache, `newLibraryWithData`, the Metal descriptor, and the Metal
pipeline-state call, which compiles when Metal's compiler cache misses. Split (pso-bench, 16 threads):

| case | per PSO on the calling thread | what dominates |
|---|---|---|
| everything warm, 25,330 HZD PSOs | 0.04-0.07 ms wall/PSO; call p50 ~0.4 ms | `mtl_pipeline` 5-10 s, `mtl_library` 2.0 s, `msc_cache_load` 1.7 s of ~17 s call-ms |
| Metal cache cold, MSC cache warm, 4,000 PSOs | call p50 22-25 ms, p99 106-148 ms, max 150-226 ms | `mtl_pipeline` (Metal compile) ~95 % |
| same, 1 thread (a render thread creating PSOs) | 8.2 ms per PSO, max 116 ms | Metal compile |
| Metal cache cold, all 25,330 (main) | 38.5 s wall at 16 threads | Metal compile |
| MSC cache cold too (live, pso_creation_hzd.md run B) | ~16 ms per MSC conversion on top | MSC |

Metal's compiler cache is the thing that misses in practice: a run with the shared cache that every unbundled
process (m4dx-replay, the Wine loader) uses ("warm") compiled 88 of the first 200 HZD pipelines anyway (same
cost as a fresh cache: 11.3 vs 9.2 ms per PSO at 1 thread). Cold Metal caches were made per run by starting
m4dx-replay from a throwaway `.app` bundle with its own CFBundleIdentifier (Metal keys its cache directory on
the bundle id), so the user's and other runs' caches were never touched.

### HZD during gameplay

- hzd3 and hzd4 (60-frame captures in gameplay) contain no `PIPELINE_CREATE_*` call in their windows (window
  call ids 2/4/7/9/10/14/18/22/26/27 only): with warm caches HZD creates every PSO at load (25,330 live before
  hzd3's window).
- Live (pso_creation_hzd.md): warm runs create none in gameplay; the cold-MSC run had one burst at t=228 s: 143
  PSOs, 18 MSC conversions, max 257 ms per call. HZD creates PSOs on its worker threads (~17 busy at load), so a
  call that long is a hitch only if the frame waits for that PSO; a Metal-cache miss is 20-200 ms per PSO.
- So on HZD the stutter is a first-run / evicted-Metal-cache problem (and load time), not a steady-state one. Other
  games create PSOs on the render thread at first sight of a material; there the 1-thread row is the hitch.

### How the replay pre-creates pipelines

m4dx-replay keeps the creation calls of pipelines that existed before the window and runs each one (the real
unix call, `REAL[call]`) the first time a command stream uses it; that time is excluded from frame CPU time.
`--pso-bench THREADS[:LIMIT]` instead creates all of them (sorted, so LIMIT picks the same set) on N threads and
exits. It now also prints per-call latency percentiles and, for deferred compiles, `ready_s` (until every
pipeline's state exists, taking them in creation order on one thread like a first use would) and the summed /
maximum first-use wait.

## Levers (all opt-in, off = the previous code path)

- `M4DX_PSO_DEFER=1` (`pso_defer.rs`): Create* does all D3D12-visible work (every error is still returned by
  Create*), then queues only the Metal pipeline-state call on a pool of the layer's threads
  (`M4DX_PSO_DEFER_THREADS`, default 16, user-initiated QoS) and returns. The first draw/dispatch that uses the PSO
  (on the queue's submit thread with the default `M4DX_ENCODE_ASYNC=queue`) runs the compile itself if no pool
  thread has started it, or waits for it, so it never draws with a missing state. A Metal failure at that point is
  logged and the PSO's draws are dropped (none on HZD's 25,330 or vkd3d). The job owns a copy of the descriptor
  (the PSO keeps the original for depth-format variants).
- `M4DX_PSO_STAGES=<n>` (`1` = 4096): in-memory memo of converted shaders (MTLLibrary + reflection) keyed by the
  shader cache's pre-rewrite key; concurrent requests for one shader convert it once. HZD: 40,057 of 48,635
  lookups hit with 4096 entries.
- `M4DX_PSO_MAXCONC=1`: `MTLDevice.shouldMaximizeConcurrentCompilation`. Metal reports 18 concurrent compile
  tasks with it; no measurable change (below). Kept as a one-line switch for other machines.
- MTL4Compiler: not implemented. Its async calls need the MTL4 pipeline descriptors (`MTL4RenderPipelineDescriptor`,
  function descriptors), i.e. rewriting pipeline.rs's descriptor code, and the compile still happens in Metal's
  compiler service, so the deferral above already gets the off-thread part. What MTL4Compiler adds that the old API
  lacks is `newRenderPipelineStateBySpecialization` (compile once with unspecialized colour formats/blend/write
  masks, specialize per PSO cheaply): worth a look. Census of HZD's 25,330 PSOs (pso-bench, temporary trace):
  8,465 distinct graphics Metal pipelines use only 5,053 distinct VS+PS pairs, so at most ~40 % of the graphics
  compiles could become specializations (less where vertex layouts also differ).
- `M4DX_PSO_ARCHIVE` (exists): measured again with a cold Metal cache, below.

## Measurements (m4dx-replay --pso-bench on hzd3's pipelines)

Metal cache cold (fresh bundle id per run), MSC cache warm, 4,000 PSOs, 16 creating threads:

| | Create* wall (all 4,000) | per call p50 / p99 / max | all states ready |
|---|---|---|---|
| main / flags off (4 runs) | 6.6 / 7.7 / 8.2 / 9.3 s | 22-25 / 106-148 / 150-226 ms | = Create* wall |
| `M4DX_PSO_MAXCONC=1` (2) | 6.7 / 7.5 s | same | = wall |
| `DEFER`, 4 threads (2) | 0.10 s | 0.31 / 1.2 / 3.7 ms | 14.2 / 15.6 s |
| `DEFER`, 8 threads (2) | 0.20 / 0.26 s | 0.45-0.5 / 4-9 / 16-28 ms | 10.5 / 11.0 s |
| `DEFER`, 16 threads (2, the default) | 0.26 / 0.37 s | 0.3-0.6 / 5-21 / 13-61 ms | 7.1 / 7.1 s |
| `DEFER` + `MAXCONC`, 4 threads (2) | 0.11 s | 0.31 / 2.0 / 4.6 ms | 14.1 / 15.9 s |
| `ARCHIVE` hit (archive written by an earlier run) (2) | 4.7 / 4.7 s | 15 / 48-51 / 57-59 ms | = wall |
| `ARCHIVE` hit + `DEFER` 16 (2) | 0.09 s | 0.32 / 0.75 / 2.5-3.6 ms | 4.5 / 4.7 s |
| `ARCHIVE` first run (writes) | 10.9 s + 4.6 s draining writes | 36 / 168 / 261 ms | |

Same, 1 creating thread, 500 PSOs: main 8.2 ms per Create* (4.1 s); `DEFER` 0.24 ms per Create* (max 1.3 ms),
everything ready after 2.9 s, the longest single first-use wait 118 ms.

Everything warm (Metal cache of the run's own bundle id filled first), all 25,330, 16 threads:

| | Create* wall, median (runs) | per call p50 / p99 |
|---|---|---|
| main (8, ABBA) | 1.11 s (1.03-1.81) | |
| `STAGES=1` (4) | 0.84 s (0.73-1.32) | 0.36-0.56 / 2-6 ms |
| `STAGES=1 DEFER=1`, 4 threads (4) | 0.39 s (0.37-0.40); all ready 0.77 s (0.70-0.88) | 0.22 / 0.58 ms |

Reading:

- Deferring the Metal compile takes it off the creating thread completely: per-call latency goes from tens to
  hundreds of ms to well under 1 ms (p99), i.e. a render thread that creates a PSO no longer hitches; the wait
  moves to the PSO's first draw on the submit thread (bounded by that one pipeline's compile, 20-120 ms, because
  the first use runs its own job instead of queueing behind the backlog).
- Total compile throughput needs ~16 pool threads to match 16 app threads (7.1 s vs 6.6-9.3 s); 4 threads take
  twice as long. Hence the default 16 (the threads mostly block on Metal's compiler service).
- `STAGES` cuts warm creation call-ms by ~3 s (cache reads and library loads 3.7 s -> 0.75 s), ~25 % of warm wall.
- `MAXCONC` changes nothing on this machine.
- Archive with a cold Metal cache: 1.4-2x faster than compiling (4.7 s vs 6.6-9.3 s), but a hit still costs ~15 ms
  per call (opening the archive file; the FailOnMiss create itself is 0.1 ms), the first run is slower (10.9 s +
  4.6 s of writes) and it is 118 MB for these 4,000 PSOs (~30 KB per D3D12 PSO, ~1.5 GB for HZD's set as before).
  With `DEFER` the per-call part is gone either way, so the archive only shortens the background work. Still
  off by default; it is the right tool if live runs show Metal's cache being evicted (2 GB shared by everything
  under the Wine loader).

## Correctness

- hzd3 replay with images (all 60 frames), `M4DX_PSO_DEFER=1 M4DX_PSO_STAGES=1 M4DX_PSO_DEFER_THREADS=16` vs main:
  worst frame 0.0035 % of pixels differ by > 8 (max 34); this build with the flags off vs main: 0.0036 % (max 35),
  the replay's usual run-to-run noise. No GPU errors or failed deferred compiles in the logs.
- `tools/run-tests.sh` with `M4DX_PSO_DEFER=1 M4DX_PSO_STAGES=1 M4DX_PSO_MAXCONC=1`: all 29 pass.
- vkd3d (full, -j 6, same flags, merged with main 192c7d4): 561 pass / 29 fail / 3 crash / 6 timeout of 599, the
  same as the baseline (pm/m166-off.csv 561/563); the only differences are the known flakes (device_factory,
  sdk_configuration*, root_signature_embedded) and test_rgb9e5_rendering crash -> timeout (failing in both).
Thread safety: PSO creation from many app threads already ran concurrently (pso-bench uses 16); the memo and the
pipeline dedupe take a per-key lock while they create, the pool and first-use waits share one per-PSO slot.

## Live result on the M4: DEFER is worse for HZD (2026-12-06)

Mac mini M4 10-core GPU, macOS 27.0.1, CrossOver 26.3, main f1c0fb1, HZD 1280×720 lowest
(`M4DX_HZD_SETTINGS=keep`). CrossOver's own Metal cache
(`$(getconf DARWIN_USER_CACHE_DIR)com.codeweavers.CrossOver.wineloader/com.apple.metal`, not the shared
macOS one) was emptied before every run; 180 s cool-down; order off, s, s, off, off, s
(s = `M4DX_PSO_DEFER=1 M4DX_PSO_STAGES=1`). Frame intervals over the last 60 s of the run:

| run | >50 / >100 / >250 ms | worst ms | fps | MHz / Mcycles per frame | mtl_pipeline CPU ms (run) |
|---|---|---|---|---|---|
| off | 10 / 4 / 1 | 267 | 53.6 | 1466 / 20.7 | 456 k |
| off | 13 / 5 / 1 | 300 | 45.4 | 1299 / 19.6 | 534 k |
| off | 18 / 2 / 0 | 233 | 50.2 | 1412 / 20.6 | 459 k |
| s | 144 / 73 / 30 | 1233 | 29.5 | 1300 / 18.1 | 579 k |
| s | 140 / 73 / 30 | 1000 | 26.8 | 1157 / 15.3 | 593 k |
| s | 134 / 80 / 41 | 1183 | 28.2 | 1083 / 20.6 | 905 k |

- With a cold cache HZD creates ~26.3k PSOs at load. Off, the compiles finish inside the creating calls at about
  the time gameplay starts, and gameplay is clean.
- With DEFER the creating calls return at once, so gameplay starts while ~240 compiles per 2 s window are still
  running (~7 of 10 cores), and draws block on uncompiled PSOs (`pso_defer_wait` ≈290–435, ~18–20 s in total).
  Total compile CPU is also higher (more parallel compiles under Rosetta).
- GPU cycles per frame are equal, so the difference is CPU-side.

Decision: `M4DX_PSO_DEFER` stays opt-in and is not a default candidate. It only helps games that create PSOs during
gameplay; for precreate-at-load games it moves the backlog into gameplay. Possible mitigations (drain before the
first Present after a burst, low-QoS workers capped at ~4) would at best match off on HZD and were not pursued.
