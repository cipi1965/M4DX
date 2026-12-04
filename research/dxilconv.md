# dxilconv on macOS (DXBC → DXIL)

**Why:** Metal Shader Converter only accepts DXIL (SM 6.x). Shader model 4/5 bytecode (DXBC) is produced by FXC, `D3DCompile` at runtime, older games and most of vkd3d-proton's tests (102 of the 188 P2-gate tests, per #18). Microsoft's DirectXShaderCompiler contains `projects/dxilconv`, the DXBC → DXIL converter that Windows drivers use. Upstream builds it only on Windows.

**What we do:** build it from source for macOS with a small patch (`tools/dxilconv/dxilconv-unix.patch`, 11 files, +247 lines). We never use the copy bundled in D3DMetal/GPTK (CLAUDE.md).
- The CMake `if(WIN32)` gate is lifted behind `-DDXILCONV_UNIX=ON`. The D3D12 headers come from DXC's own DirectX-Headers submodule.
- Windows headers are replaced by DXC's `WinAdapter` (as the macOS `libdxcompiler` uses) plus `include/Support/UnixCompat.h`: SAL annotations, `interface`, `StringCchCopyA`, `min`/`max`, a few d3d11.h constants, and no-op ETW/QPC.
- A new `tools/libdxilconv` shared library exports `DxcCreateInstance` and a plain C entry point, `m4dx_dxbc_to_dxil(dxbc, size, &dxil, &dxil_size, &diag)` + `m4dx_dxilconv_free`.
- Build: `tools/dxilconv/build.sh [x86_64|arm64]` → `~/Developer/toolchains/dxilconv-<arch>/libdxilconv.dylib`. A full DXC configure + the needed LLVM libraries takes ~10 min on an M5 Max; the result is **2.0 MB**, depending only on libSystem, libz and libc++.
- Runtime: `src/unix/src/dxilconv.rs` loads it (`$M4DX_DXILCONV_PATH` or the toolchain path). `pipeline.rs` converts any shader container that has `SHEX`/`SHDR` and no `DXIL` part before handing it to MSC.

**License:** DirectXShaderCompiler is University of Illinois/NCSA (LLVM 3.7 era). Compatible with redistribution next to our LGPL code, as long as the license text ships with the binary. The patch is under NCSA, like the files it changes.

**Results** (M5 Max, macOS 27.2.1, x86_64 dylib under Rosetta):
- dxilconv's own test corpus (`projects/dxilconv/test`, 138 `.dxbc`): **137/137 convert** (the 138th is skipped, see below). **128 then pass MSC 4.0b3**. MSC rejects legacy double ops (`splitDouble`, `legacyDoubleToSInt32`, 5 shaders), `innerCoverage`, `renderTargetGetSampleCount/Position` and `cycleCounterLegacy`.
- **MSC 4.0b3 segfaults** (instead of returning an error) on `dxbc2dxil/eval.dxbc` (EvaluateAttribute*). A shader that crashes MSC would take the game down, so converting in a helper process is worth considering (P3/P4).
- End to end: `triangletest.exe <dir> d3dcompile` compiles with Wine's `d3dcompiler_47` (vs_5_0/ps_5_0 → DXBC) and renders correctly (centroid 85 86 84).
- Batch tool: `cargo run --release --example dxbc_batch -- <dir>` (`SKIP=a.dxbc,...` for MSC crashers).
