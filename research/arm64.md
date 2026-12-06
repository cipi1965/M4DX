<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Native ARM64 build: feasibility study

Status: research and prototype only (2026-12-06). **No change to the shipping configuration or defaults.** The fixed
decision stands (`decisions.md`, "Target platforms"): CrossOver 26 (x86_64 under Rosetta) first, then ARM64 Wine
11.23+. This page answers what the move costs and what it buys, so it can be scheduled with numbers.

Every measurement on this page: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3** (hzd3 replay, main 9bf7b2f).

## Summary

- **Nothing in M4DX itself needs x86_64.** The unix side and `m4dx-replay` build for `aarch64-apple-darwin` from the
  same source with no change, and the unit tests pass natively. All six PE translation units also compile for
  ARM64EC with llvm-mingw (no x86 intrinsics or asm). Linking the PE side for ARM64EC needs an ARM64EC Wine build
  tree, which we don't have yet.
- **The "11 pipelines need dxilconv" blocker was missing tooling, not a missing feature.** Our `tools/dxilconv/build.sh` already takes
  `arm64`, and the arm64 dylib builds from the same patched source in ~2.5 min. With it, the arm64 replay creates
  every pipeline (0 failures, against 11 before) and its images match the x86_64 replay's within replay noise.
- **Native arm64 is much faster on the CPU side of the replay:** the queue thread's busy time drops from 3.30 to
  1.95 ms/frame (-41 %), Present's wait for it from 1.47 to 0.30 ms, and GPU span from 9.24 to 7.98 ms (-14 %).
  GPU busy is unchanged (5.39 vs 5.38 ms).
- **Wine side:** upstream Wine 11.23 (27 Nov 2026) and CrossOver Preview (since 31 Jul 2026) run Wine natively on
  arm64 and emulate x86/x86_64 Windows code with FEX through ARM64EC. Unix libraries there must be arm64, which is
  exactly what this prototype builds. CrossOver 27 (early 2027) is where this should land in a shipping product.
- **Estimated live gain on the M2 Pro (HZD, GPU-bound, ~30 fps): +3 to +6 % fps**, from closing most of the
  ~2 ms/frame "cpu-late mid-frame" idle. The big unknown is how fast FEX runs the game's own x86_64 code compared
  with Rosetta.

## 1. What needs x86_64 today

| Component | Today (CrossOver 26.3) | arm64 status |
|---|---|---|
| Unix side `m4dxbridge.so` (Rust) | x86_64 under Rosetta | builds unchanged for `aarch64-apple-darwin`; `cargo test --lib` 9/9 natively |
| `m4dx-replay` | x86_64 under Rosetta | builds unchanged; replays hzd3 correctly with an arm64 dxilconv (below) |
| PE side (`d3d12.dll`, `dxgi.dll`, `d3d11.dll`, `m4dxbridge.dll`) | x86_64 PE (llvm-mingw) | all 6 TUs compile for ARM64EC (`arm64ec-w64-mingw32-clang++`); link needs ARM64EC `winecrt0`/`ntdll` import libs from an ARM64EC Wine build |
| Metal Shader Converter 4.0b3 `libmetalirconverter.dylib` | x86_64 slice | **universal** (x86_64 + arm64); nothing to do |
| `libdxilconv.dylib` (DXBC → DXIL + all `m4dx_dxil_rewrite` passes) | x86_64 only in `~/Developer/toolchains/dxilconv-x86_64` | **builds for arm64** with `tools/dxilconv/build.sh arm64` (same patch, same DXC commit) |
| `libdxcompiler.dylib` (HLSL → DXIL, stream-output pass-through GS) | x86_64 only | built by the same script, arm64 works |
| CrossOver `winemac.so` (`macdrv_functions`) | x86_64 | must come from an arm64 Wine; see §3 |

Other dylibs: `otool -L` of the arm64 `m4dxbridge` lists only system frameworks (Metal, QuartzCore, CoreGraphics,
CoreVideo, Foundation, CoreFoundation, libobjc, libSystem, libiconv). Runtime-loaded: MSC, dxilconv, dxcompiler
(all three above) and the `macdrv_functions` symbol (`dlsym(RTLD_DEFAULT)`).

### Why 11 HZD pipelines need dxilconv

It isn't a DXIL feature. The 11 pipelines use **shader model 5.1 DXBC**, which MSC doesn't accept (it takes DXIL only).
A scan of hzd3's `capture.bin` for DXBC containers (`dxbcscan.py`, kept outside the repo) finds 48,647 containers:
48,494 with a `DXIL` part and **153 SM 5.1 containers (32 unique)**, each with `ISGN, OSGN, RDEF, SHEX, STAT` and no
`DXIL` part. All have RDEF creator "Microsoft (R) HLSL Shader Compiler 10.1" (FXC): 12 vs_5_1, 15 ps_5_1 and 5 cs_5_1.
Their names (`StreamingPriorityGPUComputeJobResources`,
`ForceFieldtoTextureComputeJobParams`, `PerlinTex`, ...) show they are Decima's own engine shaders, compiled with FXC
for D3D12's root-signature model (SM 5.1), not middleware. `pipeline.rs` sends any container with `SHEX`/`SHDR` and
no `DXIL` through `dxilconv::convert` first. Without the dylib that fails ("dxilconv not available"), giving 10 graphics
and 1 compute pipeline failures in the earlier arm64 replay.

A second, quieter effect: without libdxilconv, `dxilconv::rewrite_flags()` returns 0, so **every DXIL rewrite**
(typed pad, raw bounds, CalcLOD, hoisted derivatives, ...) is silently off for all 48k DXIL shaders too. That run's
images would have differed even without the 11 failures. So an arm64 build needs libdxilconv for correctness in
general, not only for SM 5.x games.

### Is there an arm64 dxilconv?

Microsoft ships dxilconv only as a Windows DLL with DXC, so there is no macOS build of any architecture upstream. Ours
is built from source (`research/dxilconv.md`), and the build script already takes the architecture:

```sh
# side build, nothing written to ~/Developer/toolchains (DXC is a scratch clone of the reference tree):
DXC=<scratch>/dxc DXC_BUILD=<scratch>/dxc-build-arm64 DXILCONV_OUT=<scratch>/dxilconv-arm64 \
DXCOMPILER_OUT=<scratch>/dxcompiler-arm64 tools/dxilconv/build.sh arm64
```

- Source: DXC 4488d1ca + main's `dxilconv-unix.patch`, with the same submodules. Result: 2.4 MB arm64
  `libdxilconv.dylib` that depends only on libSystem, libz and libc++, and exports `m4dx_dxbc_to_dxil`,
  `m4dx_dxil_rewrite(_caps)`, `m4dx_dxil_typed_pad` and `m4dx_dxilconv_free`. `libdxcompiler.dylib` arm64 comes
  from the same build. Build time ≈ 2.5 min wall for arm64 (x86_64: 1.5 min wall, 19 CPU-min).
- **Same output on both architectures:** the 32 HZD SM 5.1 shaders converted through the arm64 and x86_64 dylibs
  (both built from the same scratch tree) give byte-identical DXIL. MSC 4.0b3's CLI (universal) gives byte-identical
  metallibs from its arm64 and x86_64 slices, and is deterministic run to run.
- For shipping, the build would produce both slices, either `lipo`'d into one universal dylib or as
  `dxilconv-<arch>/` pairs as today (`dxilconv.rs` already picks `dxilconv-arm64` by `cfg!(target_arch)`).

## 2. Building and running the unix side and the replay as arm64

`tools/build.sh arm64` (new, opt-in; also `--arm64`/`aarch64`) builds only the unix side and `m4dx-replay` for
`aarch64-apple-darwin` and stages `out/aarch64-unix/m4dxbridge.so`. It skips the PE side with a message. The default
(`tools/build.sh`, x86_64) is unchanged. The replay binary is
`src/unix/target/aarch64-apple-darwin/release/m4dx-replay`. Point it at an arm64 dxilconv/dxcompiler with
`M4DX_DXILCONV_PATH` / `M4DX_DXC_PATH`, or install them as `~/Developer/toolchains/dxilconv-arm64` and
`dxcompiler-arm64`, where the loaders look by default.

### hzd3 replay, arm64 vs x86_64

Both binaries are built from 9bf7b2f, and each loads the dxilconv/dxcompiler of its own architecture, built from
one scratch tree. Each has its own shader cache (`M4DX_SHADER_CACHE`). Defaults otherwise (queue mode, chunk 8),
`M4DX_STATS=1`. Holding the GPU lock, one replay at a time.

**Correctness (image runs):** 60/60 frames compared with `tools/replay/compare.py`. x86_64 vs arm64: worst
frame 0.0085 % of pixels changed (0.0053 % against a second x86_64 run). Two x86_64 runs against each other: worst
0.0088 %. **So arm64 vs x86_64 is within the replay's own run-to-run noise.** 0 pipeline failures in both
(the earlier arm64 run without dxilconv had 11).

**Timing:** ABBA, 8 rounds per architecture, `--no-images`. Medians per frame over frames 5-59, then the median
[min-max] across runs. `submit_thread` is the queue thread's busy time (M4DX_STATS, frames 5-59 / 55).

| arch | queue thread busy (`submit_thread`) | Present's wait on it (`queue_drain`) | replay CPU per frame (`cpu_ms`) | `bridge_ms` | GPU span | GPU busy |
|---|---|---|---|---|---|---|
| x86_64 (Rosetta) | 3.298 [2.98-4.26] | 1.465 [1.26-2.42] | 9.452 [9.13-10.74] | 0.561 [0.46-1.00] | 9.237 [8.94-10.56] | 5.389 [5.29-5.65] |
| **arm64 (native)** | **1.948 [1.85-2.65]** | **0.295 [0.24-0.84]** | **8.150 [7.98-8.64]** | **0.223 [0.17-0.43]** | **7.981 [7.78-8.41]** | 5.378 [5.31-5.94] |
| change | **-41 % (1.69× faster)** | -80 % | -14 % | -60 % | **-14 %** | 0 % |

Notes:
- **The queue thread is 1.69× faster natively.** That matches the earlier Time Profiler shape (105 vs 186
  queue-thread samples per run, ~1.8×). About 85 % of that thread's time is inside Metal/AGX, so most of the gain is
  the driver no longer running translated, not our Rust code.
- **GPU busy doesn't move; GPU span drops 14 %.** The same GPU work is fed sooner, so the replay spends less
  time with the GPU idle waiting for the CPU.
- `cpu_ms` includes the replayer's own work (reading and patching the capture, ~1.5 ms/frame), which also runs
  natively in the arm64 binary. `bridge_ms` (time inside unix calls on the app thread) is the cleaner M4DX-only
  figure for that thread.
- One vkd3d run (another agent's) was active during the ABBA. The rounds were interleaved, so it affects both
  architectures alike.
- Setup (creating 43,048 objects from the capture): 3.39 s x86_64 vs 1.23 s arm64. Pipeline creation is also
  CPU-heavy (MSC, dxilconv, Metal's compiler service), but it was cold in one run and warm in the other here, so
  it isn't compared.
- `call 25 status 0xc00000bb` (3,561 failed calls) appears identically in both architectures. It is a replay quirk
  unrelated to this study.

## 3. Which Wine can load an arm64 unix side

A macOS process runs either native arm64 code or Rosetta-translated x86_64 code, never both. So an arm64 unix side
needs a **native arm64 Wine**, in which Windows x86_64 code is emulated in-process. Public state (December 2026):

- **Upstream Wine 11.23** (development release, 27 Nov 2026) builds and runs natively on arm64 macOS. x86/x86_64
  Windows code runs through **FEX**. Reported requirement: macOS 27 (CodeWeavers' Brendan Shanks: the needed APIs
  arrived in macOS 26.5). Signed builds need the cross-architecture entitlement; unsigned development builds use a
  custom loader. Fixed along the way: x18 vs the TEB, `__PAGEZERO`, 16 KB vs 4 KB pages, W^X. Wine 11.22/11.23 add
  AVX to x86_64/x86 emulation. No official macOS binary package yet; development releases ship every two weeks.
  Sources: [Phoronix](https://phoronix.com/news/Wine-11.23-Released),
  [Linux Compatible](https://www.linuxcompatible.org/story/wine-1123-adds-native-apple-silicon-support-and-closes-critical-avx-gap/),
  [Switching to Mac](https://www.switchingtomac.com/wine-11-23-native-arm64-macos-apple-silicon/),
  [Born City (DE), "10-20 % faster" claim with no benchmark behind it](https://borncity.com/news/wine-11-23-arm64-version-fuer-macos-verspricht-bis-zu-20-prozent-mehr-tempo/),
  and decisions.md's earlier links (heise, wine-devel).
- **How x86_64 PE code coexists with native code: ARM64EC.** Wine has supported ARM64EC fully since 10.0. FEX
  provides the x86_64 JIT as an ARM64EC module (the `xtajit64` replacement, `libarm64ecfex.dll`) and a WOW64 module
  for 32-bit. Per FEX: "native ARM64 variants can be used for all .so libraries (Vulkan, wine, etc.)", meaning Wine's
  unix side is plain arm64. So **our `m4dxbridge.so` must be arm64 there** (this prototype). Our PE DLLs can be
  ARM64EC (recording runs natively inside the emulated game) or stay x86_64 (emulated by FEX). Sources:
  [FEX wiki, ARM64EC](https://wiki.fex-emu.com/index.php/Development:ARM64EC),
  [Microsoft, ARM64EC](https://learn.microsoft.com/en-us/windows/arm/arm64ec),
  [CodeWeavers timeline in the Preview post](https://www.codeweavers.com/blog/mjohnson/2026/07/31/crossover-preview-the-right-to-bear-arm64-on-mac).
- **CrossOver:** the **CrossOver Preview** of 31 Jul 2026 ships native arm64 Wine on macOS with CodeWeavers' own
  macOS build of FEX, as a universal app (ARM64 Wine plus Intel Wine). It needs macOS 26.5+ (otherwise it falls back
  to Intel Wine + Rosetta) and **new bottles** (existing ones can't be converted). It includes an **ARM64 DXMT** and
  recommends DXMT for games. CodeWeavers calls it "very unpolished" for now and targets **CrossOver 27 (early 2027)**.
  CrossOver 27 will need Apple silicon and macOS Sonoma+, and drops 32-bit bottles. Rosetta 2 is expected to be
  largely gone with macOS 28 (2027).
  Sources: [CodeWeavers: CrossOver Preview, ARM64 on Mac](https://www.codeweavers.com/blog/mjohnson/2026/07/31/crossover-preview-the-right-to-bear-arm64-on-mac),
  [CodeWeavers: what's in and out for CrossOver 27](https://www.codeweavers.com/blog/mjohnson/2026/06/11/whats-in-and-whats-out-for-crossover-27).
  (codeweavers.com refused automated fetches, so these two are summarised from search snippets and reposts. Re-read
  them by hand before acting on details.)
- **box64 / Hangover:** Hangover (Wine + FEX/box64) is Linux-only. box64 isn't part of the macOS path. Not relevant here.
- **Not tested here:** no ARM64 Wine or CrossOver Preview was installed (no system-wide installs without asking). The
  ARM64 bottle path (install layout, `WINEDLLPATH` behaviour, `macdrv_functions`) is unverified.

### What the move needs in M4DX (beyond this prototype)

1. **Unix side:** ship `aarch64-unix/m4dxbridge.so` next to `x86_64-unix/` (or one universal file if Wine accepts
   one). Done here except packaging.
2. **dxilconv / dxcompiler:** ship arm64 (or universal) dylibs. Done here except packaging.
3. **PE side:** an ARM64EC (ideally ARM64X) build. Needs an ARM64EC Wine build tree for `winecrt0`/`ntdll` import
   libs and `winebuild` (`WINE_BUILD`), plus a `build-cross/arm64ec-windows.txt` (DXMT has one to borrow). The code
   compiles already. Until then, the x86_64 PE DLLs should still work under FEX, with an arm64 unix side: the
   queue thread and all Metal encoding live on the unix side, so most of the CPU gain doesn't depend on ARM64EC.
   (Unverified: it depends on Wine's unix-call thunks from emulated x86_64 code.)
4. **Window hookup (`swapchain.rs`):** we only look up CrossOver's `macdrv_functions` table. Upstream Wine 11.0's
   winemac has no such symbol (checked in the reference tree). DXMT falls back to `dlsym` of `get_win_data`,
   `release_win_data`, `macdrv_view_create_metal_view` and `macdrv_view_get_metal_layer`. Port that fallback behind
   the existing interface (decisions.md rule 5) before trying upstream Wine.
5. **Bottle tooling:** `install-bottle.sh` / `run-in-bottle.sh` assume `x86_64-unix` and CrossOver 26's layout.

## 4. Estimated live gain

Inputs:
- M2 Pro live HZD: ~30.3 fps (~33 ms per frame, `=queue` default, NOTES.md), GPU-bound. Metal System Trace
  "cpu-late: mid-frame" idle is **~2 ms/frame**: the GPU waits for the next command buffer.
- Replay on the M5 Max: native arm64 cuts the queue thread's time by 41 % and Present's wait for it by 80 %, and
  the GPU span drops 14 % while GPU busy stays the same. That GPU span drop is the replay's version of exactly the
  idle we want to remove.

Estimate:
- **M2 Pro.**
  - Its P-cores are slower than the M5 Max's, so the queue thread there takes longer than 3.3 ms/frame. Cutting it
    by ~40 % saves ≥ 1.3 ms/frame on that thread.
  - If the mid-frame idle is mostly the queue thread arriving late (likely, since the replay shows the same pattern,
    but not proven on the M2 Pro), most of the 2 ms goes away. Realistically 1-2 ms of a 33 ms frame: **+3 to +6 % fps (~31-32 fps)**.
  - Upper bound: the whole 2 ms idle, ~+6 %. Fewer frames would be "just over vsync", so pacing should improve as
    well.
- **M4 (Mac mini, 10-core GPU).** More GPU-bound than the M2 Pro, so the share is smaller. The gain is at most its
  own cpu-late idle, which hasn't been measured. Expect +0-4 %. Measure the idle first (a Metal System Trace of a
  live run) before estimating further.
- **M5 Max.** HZD live is limited by pacing near vsync and by game threads. The replay's -14 % GPU span is an upper
  bound on what the submission path can give.

Not included, and could go either way:
- **The game's own code under FEX vs Rosetta is unmeasured.** Rosetta uses the hardware TSO memory-ordering mode
  for x86 code. Whether CodeWeavers' macOS FEX can use it is not public. If FEX is slower on the game threads, it can
  eat the gain on a CPU-bound title. On HZD (GPU-bound on the M2 Pro and M4) it matters less.
- **ARM64EC PE side.** Recording in `d3d12.dll` would also run natively instead of translated. That is a further
  CPU win on the game's render threads, not counted above.
- **Shader conversion and PSO creation run natively too.** Setup in the replay is already 2.8× faster (3.39 → 1.23
  s). The same should shorten loading and first-use hitches (MSC, dxilconv, Metal's compiler service), but it
  wasn't measured here.

Recommendation:
- Keep the decision as it is: CrossOver 26 first.
- Make the next step cheap. Keep `tools/build.sh arm64` building in CI or nightly, so the arm64 unix side can't rot.
- Port the `macdrv` fallback (§3, point 4).
- When CrossOver 27 or an ARM64 Preview is installed (with the owner's OK), test an **x86_64 PE + arm64 unix**
  build first. Most of the gain is there, and it needs no ARM64EC Wine tree.

## Reproducing

All scratch, nothing in the repo or in `~/Developer/toolchains`:
1. `git clone --no-checkout ~/Developer/_ref/DirectXShaderCompiler <s>/dxc`, check out 4488d1ca, apply
   `tools/dxilconv/dxilconv-unix.patch`, init the three submodules from the reference tree's.
2. `tools/dxilconv/build.sh arm64` with the overrides above (and `x86_64` into a second build dir for a same-source
   pair).
3. `tools/build.sh arm64` (unix side + arm64 replay); `tools/build.sh` for x86_64.
4. Holding the GPU lock: `M4DX_DXILCONV_PATH=... M4DX_DXC_PATH=... M4DX_SHADER_CACHE=<per-arch dir> M4DX_STATS=1
   timeout 150 m4dx-replay $S/captures/hzd3 <out> [--no-images]`, ABBA, `tools/replay/compare.py` for the images.
