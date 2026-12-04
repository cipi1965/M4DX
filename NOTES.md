# NOTES: state and findings

## 2026-12-03: Phase 0 started

**Machine for this repo: Apple M5 Max (40-core GPU), 64 GB, macOS 27.2.1, SDK 27.2, Metal 4 supported.**
This is *not* the machine PLAN.md was written on (M2 Pro, with `~/Developer/HZD-silicon`, `HZD-pcshaders` and their measurements). Those repos and tools are not on this Mac. CrossOver is installed here (with a Steam bottle); no meson, no mingw yet (`brew install meson mingw-w64` will be needed for P1).

### Done
- Repo created (`git init`, nothing committed yet). PLAN.md copied in (the reviewed version from ~/Downloads).
- `bench/encbench.m`: Metal 4 microbenchmarks B1, B2, B3, B7. Results in `bench/results/`, analysis in `research/cost_model.md`.
- Research done: `research/metal4.md`, `research/licenses.md` (Q0), `research/dxmt.md`, and `research/decisions.md` (Q0–Q6, pending the user's OK on the license and the loading method).
- PLAN.md merged with the friend's newer revision (`~/Downloads/PLAN (1).md`: D3DMetal ~0.2 ms vs native ~0.03 ms per empty pass on the M2 Pro).
- References cloned read-only: `~/Developer/_ref/dxmt`, `~/Developer/_ref/vkd3d-proton`.
- **CrossOver 26.3's Wine is x86_64-only**: the layer's unix side runs under Rosetta (see decisions.md).

### P1 progress (2026-12-03)
- Toolchain: llvm-mingw 20261202, meson, Rust 1.100 (aarch64 + x86_64-apple-darwin), MSC 4.0b3 (+3.0 fallback) in `~/Developer/toolchains/`. Wine 11.0 (CrossOver 26.3's base) partially built in `~/Developer/toolchains/wine-11.0-build` for winebuild, winecrt0 and the ntdll import lib.
- **Bridge works:** `bridgeprobe.exe` → builtin `m4dxbridge.dll` → Wine unix call → Rust `m4dxbridge.so` (x86_64 under Rosetta) → Metal 4 device, in test bottle `m4dx-test`.
- Build: `tools/build.sh`. Install into the test bottle: `tools/install-bottle.sh`. Run: `tools/run-in-bottle.sh out/tests/bridgeprobe.exe`.
- How loading works under CrossOver: `research/decisions.md` Q6.

- **P1 exit test PASSED (2026-12-04):** see MILESTONES.md. d3d12.dll/dxgi.dll are *native* DLLs selected with `WINEDLLOVERRIDES=d3d12,dxgi=n,b`: Wine searches its own DLL dir before WINEDLLPATH, so builtins of the same name as CrossOver's can't win. Only `m4dxbridge.dll` is a builtin.
- COM: `tools/gen_stubs.py` generates stub base classes from the mingw headers (every unimplemented method logs `m4dx: stub ...` once). Struct returns use `WIDL_EXPLICIT_AGGREGATE_RETURNS` (MSVC ABI).

### P2 progress
- Plan: `research/p2.md`. Test shaders: `tools/compile-hlsl.sh` (Microsoft DXC under Wine).
- **MSC runs from Rust** (`src/unix/src/msc.rs`, runtime-loaded via libloading; bindings generated from the local MSC headers at build time). `cargo test --release --test msc_triangle` converts `tests/triangle/*.dxil` and loads both as MTLLibrary.
- M5 Max hot benchmark (`--heat 2`, friend's encbench from PR #2): fixed encoder cost ~2 µs, sync +2.5–3 µs per boundary, full-screen split 10–44 µs. CSV kept locally until PR #2 is merged.
- PR #3 (friend): HZD's "empty" encoders were not empty; the merge payoff on HZD is ~0.5–1 ms on the M2 Pro. PRs #2/#3 await Matteo's merge.

### State (2026-12-04, night): end of P2, P3 started
- **Working:** root signatures (RTS0, deserializers), graphics + compute PSOs via MSC; DXBC (SM 4/5) via dxilconv built for macOS (`research/dxilconv.md`); descriptor heaps in MSC's `IRDescriptorTableEntry` format; every root parameter kind; textures 1D/2D/3D/cube/arrays/MSAA with views; samplers; committed + placed resources and heaps; all copy kinds; draws/indexed draws/dispatches; bundles; queries (timestamps are encode-time CPU nanoseconds for now; occlusion is always 1); single-argument ExecuteIndirect; UAV clears (built-in Metal kernels); DXGI 1.6.
- **Samples:** Microsoft's D3D12 HelloWorld samples (Triangle, Texture, ConstBuffers, FrameBuffering, Bundles) render correctly (`tools/build-samples.sh`, checked by `tools/run-tests.sh` through frame captures).
- **Debug switches:** `M4DX_CAPTURE_FRAME=N M4DX_CAPTURE_PATH=x.bmp` (back-buffer capture), `M4DX_DUMP_REFLECTION=1` (MSC reflection, including the top-level AB layout), `M4DX_TRACE=1` (dispatch trace).
- **vkd3d-proton tests:** `tools/run-vkd3d.py <dir with d3d12.exe> out.csv native.csv`. The binaries come from the PC session's draft release `win-tests-20261204` (collaborators only; keep it a draft).
- **Known gaps:** typed buffer views, UAV counters, ExecuteIndirect with count buffers / multi-argument signatures, GS/HS/DS, ResizeBuffers, ID3D12Device1+ interfaces, real GPU timestamps (MTL4CounterHeap), occlusion queries, MSC segfaults on some shaders (convert in a helper process?).

### Key finding so far
On the M5 Max, the per-render-encoder fixed cost is **5–8 µs**, not the 0.5–1.4 ms measured for "empty" encoders in HZD on the M2 Pro. Splitting a full-screen pass costs 16–47 µs at 1920x1200; a fence chain adds 7–12 µs per boundary; suspend/resume is free. For a ~216-encoder frame that is 3.5–10 ms of boundary cost: worth attacking, but it doesn't explain HZD's 17.3 ms all-null frame. See `research/cost_model.md`, "Open questions".

### Next
- Run `bench/encbench all` on the M2 Pro to check whether the GPU generation explains the difference.
- Find out what HZD's ~1 ms encoders contain (capture on the M2 Pro).
- ~~Correctness test for Fragment→Vertex barriers~~ Done (`bench/fvbarrier.m`): **not honoured inside a render encoder.** A PS→VS dependency forces an encoder split.
- B4 (binding), B5 (residency), B6 (pipeline creation) are not written yet.

## 2026-12-04: M2 Pro benchmarks (Gioele's session)
- `bench/encbench all` on the M2 Pro (macOS 27.0.1): cold and `--heat 2` runs in `bench/results/m2pro-*`. Analysis: `research/cost_model.md`, "M2 Pro".
- **New `--heat MS` option**: cold samples let DVFS drop the GPU clock and inflate small costs 2–3× on the M2 Pro. Use `--heat 2` for every new run (the M5 Max table should be redone hot).
- M2 Pro hot: 11–14 µs per empty encoder; full-screen split 30 µs (1 RT+D) to 110 µs (4×RGBA16F+D32); fence chain +2–7 µs. On older GPUs merging (P6) is worth more per boundary than sync (P5).
