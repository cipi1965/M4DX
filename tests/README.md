# Windows test binaries (P2/P3 reference)

Reference D3D12 programs for running under M4DX, plus their results on native Windows. **No binaries in git**: they are in a
zip built from the scripts in `tests/win/` (see "Binaries" below).

## Contents

| program | source (commit) | toolchain | notes |
|---|---|---|---|
| `vkd3d-proton/d3d12.exe` | [vkd3d-proton](https://github.com/HansKristian-Work/vkd3d-proton) `0959f0e` (2026-12-03), `tests/d3d12*.c` | **llvm-mingw 20261117** (LLVM 23.1.6, ucrt, x64) | 599 tests; LoadLibrary's `d3d12.dll`, so it runs against whatever D3D12 Windows / Wine loads. Imports only system DLLs (ucrt). |
| `samples/D3D12HelloTriangle` | [DirectX-Graphics-Samples](https://github.com/microsoft/DirectX-Graphics-Samples) `f07dd94` (2026-12-01) | **MSVC** v145 (VS 18), Windows SDK 10.0.26100 | WRL/ComPtr, so not llvm-mingw. Shaders precompiled: **DXIL** `.cso` |
| `samples/D3D12HelloTexture` | same | MSVC | DXIL `.cso` |
| `samples/ModelViewer` | same, `MiniEngine/ModelViewer` (Sponza) | MSVC + NuGet + vcpkg | shaders compiled into the exe; the ones checked are DXIL |

**The samples need no DXBC→DXIL step.** Current upstream compiles their shaders with dxc at build time (DXIL), not with
`D3DCompile` at run time. Each sample folder ships Microsoft's **Agility SDK** (`D3D12\D3D12Core.dll`, selected by the exe's
`D3D12SDKVersion`/`D3D12SDKPath` exports) plus `dxcompiler.dll`/`dxil.dll`. Under our layer, either ignore the Agility exports or
delete the `D3D12\` folder, so that our `d3d12.dll` is the one used.

## Native reference results

Machine: Windows 11 Pro 26100, AMD Ryzen 5 5600X, **AMD Radeon RX 6700 XT** (native D3D12; Adrenalin driver).

**vkd3d-proton suite, one test per process** (`tests/win/run_vkd3d_native.py`, 120 s timeout; per-test CSV:
`tests/win/vkd3d_native_rx6700xt.csv` with executed/failures/skipped/todo counts and the first failure):

| result | tests |
|---|---|
| pass | 529 |
| fail | 53 |
| crash (process died, no summary line) | 17 |
| timeout | 0 |

Native failures are expected: vkd3d-proton's tests encode Vulkan-side and vendor-specific behaviour. The native-failing set is
dominated by AMD/driver features: ray tracing (5 fail + 3 crash), WMMA/AGS float8 (10 fail + 1 crash), MSAA queue copies (4), ROVs (2), sparse/tiling,
tessellation edge cases, `precise`/msad/rgb9e5 corner cases. Under M4DX, compare per test against this CSV: a test that passes
natively and fails on M4DX is ours to fix; one that already fails natively can't serve as a reference.
Running everything in one process instead dies at `test_nop_tessellation_shaders` (segfault) after 179 tests, so use the
per-test runner.

**Samples:** HelloTriangle, HelloTexture and ModelViewer start, present, and keep running (8 s smoke test, no exit).

## Build

Paths in the scripts are the PC's (`C:\Users\Administrator\Documents\m4dx-work`, `D:\m4dx-work`); edit `W` at the top.
- vkd3d-proton tests: `tests/win/build_vkd3d_tests.sh` (Git Bash). Needs llvm-mingw (with its `widl`), glslang 16.6.0
  (`glslang.exe` on PATH; the meson setup requires it even though the tests only use precompiled shaders), meson and ninja
  (pip), and the vkd3d-proton submodules. Builds only the `tests/d3d12.exe` target.
- Samples: `tests/win/build_samples.bat` (HelloTriangle, HelloTexture; `nuget restore` then MSBuild) and
  `tests/win/build_modelviewer.bat` (MiniEngine: `nuget restore` of `Core` and `ModelViewer`, then vcpkg, which MSBuild
  drives through `VCPKG_ROOT`).
- Toolchains are pinned to releases more than two weeks old (llvm-mingw 20261117, glslang 16.6.0).

## Binaries

`m4dx-win-tests-20261204.zip` (105 MB, SHA-256 `73545f190fd41ffd0df07f6c1c4ef69b1da72c9ca3b0564a05b85f8ba1d3fa2a`), on the
PC at `D:\m4dx-work\`. It holds `vkd3d-proton/` (`d3d12.exe`, `d3d12_tests.h` for the test list, the runner, native CSV) and
`samples/` (three folders, PDBs removed). It isn't attached anywhere public yet: it contains redistributables from Microsoft
(Agility SDK, DXC, WinPixEventRuntime) and the Sponza assets.

To run the vkd3d tests under Wine/M4DX:
`python tests/win/run_vkd3d_native.py <wine wrapper or d3d12.exe> d3d12_tests.h out.csv` (wrap `d3d12.exe` in a
`.bat` or script that starts it inside the bottle, keeping `VKD3D_TEST_MATCH` in the environment).
