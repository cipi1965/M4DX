<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# MSC 3.0 vs MSC 4.0b3 codegen: in or out as the cause of Apple8's extra GPU work?

**Question (Matteo, 2026-12-06).** On the M2 Pro (Apple8) both Metal 4 stacks, D3DMetal 4.0b3 and M4DX (MSC 4.0b3),
do ~22 % more GPU work per HZD frame than D3DMetal 3.0 (classic Metal, MSC-3-era converter). On the M5 Max, 4.0b3 is
faster than 3.0. Does the converter's codegen explain it?

**Approach.** Keep everything else fixed and swap only the converter: the same M4DX build, the same Metal 4 API
use, the same capture, with Apple's standalone MSC 4.0b3 in one arm and MSC 3.0 in the other
(`M4DX_MSC_PATH`). If the MSC 3 arm does ~20 % less GPU work on the M2 Pro, MSC codegen is the cause; if both
arms are equal, it isn't, and the gap sits in the Metal 4 path (API use, driver) rather than in the shaders.
D3DMetal is never looked inside (CLAUDE.md): only the standalone MSC releases in `~/Developer/toolchains/msc-3.0`
and `msc-4.0b3` are used.

Status: kit ready (`tools/msccompare/`). M5 Max control: see Results. M2 Pro and M4: to run.

## What MSC 3.0 lacks compared with what M4DX uses

Compared: the headers (`include/metal_irconverter*`) of both toolchains and the dylibs' exported symbols (`nm -gU`).

- **Functions:** none missing. Every `IR*` function declared in the 4.0b3 `metal_irconverter.h` is exported by the
  3.0 dylib, including all 41 M4DX calls (msc.rs: compiler create/options/compile, root signatures, reflection,
  metallib, stage-in synthesis). 4.0b3 exports one extra C symbol, `IRCompilerSetNodeShaderDescriptorOverrides`,
  which isn't in its public header and which M4DX doesn't call. The two `metal_irconverter.h` differ in 8 lines.
- **Enums:** 4.0 added `IRCompatibilityFlagDisableNanInfOptimization` (bit 9) and
  `IRCompatibilityFlagEnsureTGMemoryCoherency` (bit 10). M4DX sets bit 9 by default (`compat_flags()`: 0x20d =
  BoundsCheck | TextureMinLODClamp | SamplerLODBias | DisableNanInfOptimization). MSC 4.0 turned the NaN/Inf
  optimisation on by default; before 4.0 it was always off (MSC 4 user manual, "NaN/Inf optimization"). So with
  MSC 3.0 the bit is dropped (flags 0x00d), which gives the same semantics M4DX asks of 4.0b3. Bit 10 isn't used.
  `IRErrorCodeUnknown` changed value (only affects error messages).
- **Structs and runtime header:** identical apart from the new `IRRuntime4*` Metal 4 draw helpers (inline header
  code M4DX doesn't use; gsemu.rs binds the same draw-argument buffers itself). The tessellator tables are
  byte-identical. Reflection layouts (`IRVersioned*Info`) are unchanged, so the 4.0b3-generated bindings read 3.0's
  reflection correctly.
- The user manuals' other differences: 4.0 adds 2D compute derivatives and drops the "Draw Parameters" section (M4DX
  still binds them whenever reflection says `needs_draw_params`, for either version).

## Code (opt-in, default unchanged)

- `msc.rs`: `M4DX_MSC_PATH` (already the dlopen override) now tries only that dylib (an A/B arm can't silently fall
  back to 4.0b3), logs `m4dx: MSC from M4DX_MSC_PATH: <path> (4.x|pre-4.0)` once, and for a pre-4.0 dylib masks
  bits 9-10 out of the compatibility flags (logged once). Pre-4.0 = the dylib lacks
  `IRCompilerSetNodeShaderDescriptorOverrides`; `M4DX_MSC_PRE4=0|1` overrides the guess. Without `M4DX_MSC_PATH`
  nothing changes (no log, same candidates, same flags).
- Shader-cache keys (`shader_cache::key`, `key_pre`) already hash the MSC dylib's path, size and mtime, so the two
  converters never share entries even in one cache directory. The pipeline caches key on the converted code
  (`pso_cache::library_id` of the metallib). The kit still gives each arm its own fresh `M4DX_SHADER_CACHE`.
- `M4DX_MSC_DUMP=<dir>` (`msc_dump.rs`, diagnostic): every converted shader as `<hash>-<variant>.metallib` plus
  `shaders.csv`, and `pipelines.csv` with the PSO-cache key, a converter-independent pipeline identity and, for compute
  pipelines, `maxTotalThreadsPerThreadgroup`, `threadExecutionWidth` and `staticThreadgroupMemoryLength` read from
  the Metal pipeline on the machine. `hash` = FNV-1a 64 of the application's bytecode (the M4DX_SHADER_DUMP name),
  `variant` = the conversion inputs other than the converter (root signature, DXIL-rewrite flags, options).

## The kit (`tools/msccompare/`)

1. **`replay_ab.sh <capture> <out> [rounds]`: end-to-end A/B, the decisive test.** Fresh shader cache per arm;
   one image replay per arm (`--uav-barriers`, cold: every shader converted by that arm's MSC) and
   `tools/replay/compare.py msc4-img msc3-img`; then ABBA rounds of `--uav-barriers --no-images` with
   `M4DX_STATS=1 M4DX_STATS_GPUFREQ=1`. `agg.py` reports per arm the median GPU busy ms (frames 5..), the GPU
   clock (last stats window) and **Mcycles/frame = busy ms x MHz / 1000**, and the paired per-round change of msc3
   vs msc4 over all rounds and over clock-matched rounds (MHz within 10 %). Mcycles/frame is the number to compare
   across machines and clocks ("GPU work"). Each run's log must show the converter line, or the run counts as
   failed; `failed_calls` (summary.json) must be equal in both arms.
2. **`static.sh <capture> <out>`: per shader and per pipeline, no timing.** One `--no-images` replay per arm with
   `M4DX_MSC_DUMP` and `M4DX_PSO_ARCHIVE` (one `MTLBinaryArchive` per pipeline = the GPU binary Metal compiled
   for this GPU), then `static.py`: per shader metallib bytes and AIR instruction counts (`metal-objdump -d`, the
   Metal toolchain's LLVM disassembler; skipped if it isn't installed), per pipeline the archive bytes, and for
   compute pipelines the occupancy proxies above. Ranked by native GPU time
   (`bench/results/pc-rx6700xt-ridegrass-perpass.csv`, pass time split over its listed PS/CS by draw count) when
   the hashes match, else by metallib size. Writes `static_shaders.csv`, `static_pipelines.csv`, `static.txt`.
   `PSO_BENCH=8` creates every pipeline in the capture instead of the 60 frames' (slow).
   - The metallib/AIR columns are machine-independent (MSC runs on the CPU, M4DX sets no GPU family), so they only
     need one machine. The archive sizes and the compute occupancy proxies come from the machine's GPU compiler:
     those are the per-machine columns.
3. **Per-shader GPU timing with dummy resources: not done.** HZD's shaders read root-signature descriptor tables,
   bindless heaps and real texture formats/sizes; tools/mscrun runs one shader with a hand-built table, and
   generalising it to ~40 HZD shaders with valid resources is not cheap. If the replay A/B shows a gap, the next step
   is per-encoder GPU time of both arms in Metal System Trace (`xctrace`) on the M2 Pro replay, which ranks passes
   with real resources.

Both scripts: run from the worktree whose build is tested; one replay at a time (they refuse to start while
another replay runs and wait while a vkd3d run is active); `GPU_LOCK=<dir>`, `QUIET_LOCK=<path>`, `REQUIRE_AC=1`
for the M5 Max agents' rules; `MSC4`/`MSC3` = the two lib dirs (default `~/Developer/toolchains/msc-4.0b3/lib`,
`msc-3.0/lib`); they refuse converters inside D3DMetal/GPTK/CrossOver. Each output dir gets `machine.txt`
(`tools/msccompare/machine.sh`: chip, GPU cores, macOS, CrossOver) and the commit.

## Running it on another Mac (M2 Pro, M4)

Needs: the usual M4DX build toolchain, MSC 4.0b3 and **MSC 3.0** (Apple's standalone "Metal Shader Converter 3.0"
from developer.apple.com, or a copy of the M5 Max's `~/Developer/toolchains/msc-3.0`; put `libmetalirconverter.dylib`
in `~/Developer/toolchains/msc-3.0/lib` or pass `MSC3=<dir>`), coreutils `timeout`, python3 + numpy, and a capture:
the M5 Max's `hzd4` (7.0 GB, wire v29, 60 frames; copy it), or one recorded on that Mac with
`tools/hzd.sh launch M4DX_CAPTURE=<dir> M4DX_CAPTURE_TRIGGER=<file> M4DX_CAPTURE_FRAMES=60` (research/replay.md).
The replay maps the capture and recreates its ~6 GB of resources: ~16 GB of free memory, one replay at a time.
Optional: the Metal toolchain (`xcrun -f metal-objdump`) for AIR counts.

```sh
cd ~/Developer/d3d12-metal-layer && git fetch origin
git worktree add ~/m4dx-msc34 origin/msc3-vs-msc4 && cd ~/m4dx-msc34
tools/build.sh                                      # builds src/unix/target/x86_64-apple-darwin/release/m4dx-replay
CAP=/path/to/hzd4                                   # capture dir (capture.bin, meta.json)
tools/msccompare/static.sh "$CAP" ~/msccompare/static            # ~2 replays, a few minutes
tools/msccompare/replay_ab.sh "$CAP" ~/msccompare/ab 8           # 2 image + 16 timing replays
# send back: ~/msccompare/ab/result.txt, compare.txt, machine.txt; ~/msccompare/static/static.txt + the two CSVs
```

Machine quiet (no game, no vkd3d, no other replay), on AC power, same power mode as the D3DMetal comparison.
The M2 Pro's GPU clock drops when the GPU idles between frames (research/gpu_perfstate.md); Mcycles/frame
normalises for it, and the clock-matched line drops rounds where the arms ran at different clocks.

Optional live cross-check (the 22 % was measured live): `tools/popcheck/record-hzd.sh` speed runs, ABBA,
`msc4_rN` with `M4DX_MSC_PATH=$HOME/Developer/toolchains/msc-4.0b3/lib M4DX_SHADER_CACHE=$HOME/msccompare/live-msc4`
and `msc3_rN` with `M4DX_MSC_PATH=$HOME/Developer/toolchains/msc-3.0/lib M4DX_SHADER_CACHE=$HOME/msccompare/live-msc3`
(add `M4DX_STATS_GPUFREQ=1`), then `tools/popcheck/gate.py`. The first launch of each arm converts all of HZD's
~71k shaders (minutes, `POPCHECK_LOAD_MAX=1800`), so do one throw-away warm-up run per arm.

## What the outcomes mean

| M2 Pro, msc3 vs msc4 Mcycles/frame | reading |
|---|---|
| about -15 to -22 % (msc3 faster), images equal | **MSC 4.0b3 codegen is the cause** on Apple8. Then the static run says where: shaders whose GPU binary (archive) grows or compute pipelines whose max threads per threadgroup drop under 4.0b3 on the M2 Pro but not on the M5 Max point at backend register pressure / occupancy for MSC 4's AIR. Report to Apple (Feedback) with the shader pair; meanwhile consider MSC 3.0 for Apple8 or per-shader flags. |
| within about ±3 % | **MSC ruled out.** Both converters give the same GPU work on the same Metal 4 path, so the 22 % sits in what the two Metal 4 stacks share against D3DMetal 3.0: the MTL4 API path itself (encoders, barriers, residency, argument tables) or the driver on Apple8. Next: classic-Metal vs MTL4 microbenchmarks on the M2 Pro. |
| -5 to -12 % | Partly codegen. Rank shaders with static.sh and, if needed, per-encoder times in Metal System Trace. |
| msc3 slower | MSC 4 helps; the gap is elsewhere (as above). |

Controls: the M5 Max and the M4 (Apple9) run the same kit. A converter effect that shows on the M2 Pro and
not on the others is Apple8-specific (backend). The M5 Max is also the check that the kit itself works (images
equal, same failed_calls, both converters confirmed in the logs).

## Results

Capture hzd4 (60 frames, wire v29), `m4dx-replay --uav-barriers`, frames 5-59. Commit: the PR head.

### Replay A/B (replay_ab.sh)

| machine | rounds | msc4: busy ms / MHz / Mcycles | msc3: busy ms / MHz / Mcycles | msc3 vs msc4 Mcycles/frame (paired, median [range]) | images |
|---|---|---|---|---|---|
| M2 Pro (Apple8) | | | | | |
| M4 (Apple9) | | | | | |
| M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3 | pending | | | | |

### Static (static.sh)

| machine | shaders (both) | metallib msc3 vs msc4 | AIR instr | GPU binary (archive) median | compute: max threads lower / higher under msc3 |
|---|---|---|---|---|---|
| M2 Pro (Apple8) | | (same as M5 Max) | (same as M5 Max) | | |
| M4 (Apple9) | | (same as M5 Max) | (same as M5 Max) | | |
| M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3 | pending | | | | |
