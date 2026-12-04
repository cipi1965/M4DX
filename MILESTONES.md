# Milestones

Every entry records the machine. Exit tests are defined in PLAN.md section 4.

## P1 Skeleton: DONE (2026-12-04)
**Exit test:** a trivial D3D12 app (clear + present) shows a colour in a CrossOver bottle.
**Result: PASS** on Apple M5 Max, macOS 27.2.1, CrossOver 26.3 (Wine 11.0), bottle `m4dx-test`.

`tests/clear/cleartest.exe`:
- opens a 640x400 window, creates our own DXGI factory/adapter (`Apple M5 Max`), D3D12 device, direct queue, flip-discard swapchain (2 × R8G8B8A8_UNORM) and RTV heap;
- 121 frames: barrier → ClearRenderTargetView → barrier → ExecuteCommandLists → Present(1) → Signal + SetEventOnCompletion;
- reads the centre pixel back through the bridge: `64 128 191 255`, expected `~64 128 191 255` → PASS;
- a window screenshot shows the final colour on screen.

Path exercised: C++ `d3d12.dll`/`dxgi.dll` (native PE) → `m4dxbridge.dll` (Wine builtin) → Rust `m4dxbridge.so` (x86_64, Rosetta) → Metal 4 (MTL4CommandQueue, allocators, residency set, MTLSharedEvent fences, CAMetalLayer via CrossOver's `macdrv_functions`, waitForDrawable/signalDrawable).

Mode: reference interpreter (one encoder per operation, full queue barrier before each). Present draws the back buffer into the drawable with a tiny full-screen pass, since CAMetalLayer can't display RGBA8.

Reproduce:
```sh
tools/build.sh && tools/install-bottle.sh && tools/run-in-bottle.sh out/tests/cleartest.exe
```

## P2 step: first triangle (2026-12-04)
**Result: PASS** on Apple M5 Max, macOS 27.2.1, CrossOver 26.3, bottle `m4dx-test`.

`tests/triangle/triangletest.exe` is HelloTriangle-shaped:
- root signature from `D3D12SerializeRootSignature` → `CreateRootSignature` (our RTS0 parser → MSC `IRRootSignature`);
- PSO from precompiled DXIL via Metal Shader Converter (vertex fetch: buffers at 6+slot, attributes at 11+reflected index);
- vertex buffer in an upload heap (`Map` gives the shared-storage pointer, `GetGPUVirtualAddress` gives the Metal `gpuAddress`);
- `OMSetRenderTargets` / `ClearRenderTargetView` / `DrawInstanced(3)`, 60 frames presented.

Result: centroid pixel `85 86 84` (expected ~85 85 85) and corner `0 51 102` (clear colour). The screenshot shows the red/green/blue triangle.

Reproduce: `tools/build.sh && tools/install-bottle.sh && tools/run-in-bottle.sh out/tests/triangletest.exe "Z:$PWD/tests/triangle"`

## P2 step: descriptor heaps, root parameters, textures (2026-12-04)
**Result: PASS** on Apple M5 Max, macOS 27.2.1, CrossOver 26.3, bottle `m4dx-test`.

`tests/quad/quadtest.exe` draws a textured, indexed quad that uses every root parameter kind:
- root signature 1.1 with 4 root constants (b0), a root CBV (b1), an SRV table (t0) and a sampler table (s0). Root arguments go into MSC's top-level argument buffer (per-draw copy from an upload ring, bound at buffer 2);
- shader-visible heaps are shared `MTLBuffer`s of 24-byte `IRDescriptorTableEntry`, so a GPU descriptor handle is a Metal GPU address. The SRV is built in a CPU-only heap and copied in with `CopyDescriptorsSimple`. The sampler comes from a deduplicated `MTLSamplerState` with `supportArgumentBuffers`;
- a 2x2 default-heap texture uploaded with `GetCopyableFootprints` + `CopyTextureRegion`, plus a vertex buffer copied with `CopyBufferRegion`;
- `IASetIndexBuffer` (R16) + `DrawIndexedInstanced(6)`.

All four tinted texel quadrants, the background and the offset edge read back exactly. cleartest, rootsigtest and triangletest still pass.

Not yet done: typed buffer views, UAV counters, texture→texture/buffer copies, 1D/3D/cube views, compute.

Reproduce: `tools/build.sh && tools/install-bottle.sh && tools/run-in-bottle.sh out/tests/quadtest.exe "Z:$PWD/tests/quad"`

## P2 step: compute + depth (2026-12-04)
**Result: PASS** on Apple M5 Max, macOS 27.2.1, CrossOver 26.3.
- `computetest.exe`: compute PSO through MSC (threadgroup size from MSC reflection), compute root signature with a root constant, an SRV table (structured buffer) and a root UAV. Two dispatches with a UAV barrier between them, then a copy to a readback heap: all 256 values correct.
- `depthtest.exe`: D32_FLOAT DSV, `ClearDepthStencilView`, depth LESS + write. Three overlapping triangles drawn near-first; the nearest one wins at every probe.
- Bug found by computetest: resources created *while encoding* (upload-ring chunks for root arguments) weren't in the committed residency set, so a single submission read zeros. Residency is now committed again right before each queue commit.
- `CreateCommandList` now returns an open list with the initial PSO set (it was ignored before).
- `tools/run-tests.sh` runs the whole suite. Set `M4DX_DUMP_REFLECTION=1` to print MSC reflection per shader, and `M4DX_TRACE=1` to trace dispatches.

## P2 step: heaps, placed resources, texture copies, formats (2026-12-04)
**Result: PASS** (`heapstest.exe`, plus the whole suite) on M5 Max / macOS 27.2.1 / CrossOver 26.3.
- `CreateHeap` creates a placement `MTLHeap` (default/upload/readback storage). The heap is resident; the resources placed in it are not added individually. `CreatePlacedResource` works for buffers and textures. `GetResourceAllocationInfo` uses Metal's heap size/align, rounded up to D3D12's 64 KiB (4 MiB for MSAA) granularity.
- Textures: 1D (Metal has no 1D mips, so only level 0 is kept, with a log line), 2D, 3D, arrays, MSAA. Views: 1D/2D/3D/cube/cube array/2D MS. Out-of-range copies and views are skipped instead of tripping Metal's assertions.
- Copies: buffer↔texture (placed footprints, boxes), texture→texture regions, `CopyResource` on textures. All 4096 texels verified after upload → A → B (+ boxed copy) → C (CopyResource) → readback.
- Full DXGI format table: TYPELESS families, BC1–7, packed formats. Typeless depth resources are created as Metal depth formats, and their colour SRVs (R32_FLOAT, R24_X8) read the depth texture.

## P2 milestone: Microsoft's D3D12 HelloWorld samples run (2026-12-04)
**Result: PASS** on M5 Max / macOS 27.2.1 / CrossOver 26.3. Unmodified upstream logic, built from source with llvm-mingw by `tools/build-samples.sh`, shaders compiled to DXIL with DXC:
HelloWindow, **HelloTriangle, HelloTexture, HelloConstBuffers, HelloFrameBuffering, HelloBundles** all render correctly, checked against frame captures. No stubs are hit.
- The build patches *copies* of the sources only for the mingw ABI: `p->GetDesc()`-style aggregate returns become `M4DX_AGG(p, GetDesc)`, plus `_uuidof`, char8_t, and a WRL `FileHandle` shim. The binaries match what MSVC would produce at the D3D12 boundary.
- New: `ExecuteBundle` (bundles are inlined streams), DXGI `IDXGIFactory7`/`IDXGIAdapter4`/`IDXGISwapChain4` (`EnumAdapterByGpuPreference`, `CheckFeatureSupport`), and broad `ID3D12Device::CheckFeatureSupport` (options 0–13, architecture, format support, root signature 1.1, SM 6.6, MSAA levels).
- Debug: `M4DX_CAPTURE_FRAME=N M4DX_CAPTURE_PATH=x.bmp` writes the back buffer of presented frame N. `tools/check-capture.py` checks pixels, and `tools/run-tests.sh` runs the samples when they're built.

## P2 step: DXBC (SM 4/5) shaders via dxilconv built for macOS (2026-12-04)
**Result: PASS.** `triangletest.exe … d3dcompile` compiles its shaders at runtime with `D3DCompile` (vs_5_0/ps_5_0 → DXBC). The layer converts them with Microsoft's dxilconv, built from source for macOS (`tools/dxilconv/`), then MSC; the pixels are correct. dxilconv's own corpus: 137/137 convert, 128 also pass MSC. Details and caveats (MSC segfaults on one shader) are in `research/dxilconv.md`.

## P3 start: engine-level APIs, vkd3d-proton baseline (2026-12-04)
- vkd3d-proton's d3d12 test suite (Windows binary from the PC session) runs under M4DX with `tools/run-vkd3d.py`. Baseline before this step: **300 of the 529 natively-passing tests pass** (10 crash, 45 time out). The top missing API was `GetHeapProperties` (127 tests).
- New: timestamp/occlusion/statistics query heaps (timestamps are encode-time nanoseconds for now), single-argument `ExecuteIndirect` (draw / draw indexed / dispatch: D3D12's argument structs have Metal's indirect layout), `ClearUnorderedAccessView{Uint,Float}` (built-in Metal kernels that reach the view by `gpuResourceID`), `ResolveSubresource`, blend factor, stencil ref, `GetHeapProperties`/`GetCustomHeapProperties`, root-signature deserializers, `D3D12GetInterface`, and the d3d12.dll ordinals MSVC imports use (101/102).
- `misctest.exe` covers clears, queries, `ExecuteIndirect` and deserializers; suite 17/17.

## P3 milestone: MiniEngine ModelViewer renders Sponza (2026-12-04)
**Result: PASS** on M5 Max / macOS 27.2.1 / CrossOver 26.3: Microsoft's MiniEngine ModelViewer (unmodified, MSVC build) runs with TAA, SSAO, bloom, HDR tone mapping, motion blur, the light grid and its HUD, at 1920x1080 internal resolution, presenting at the display's 120 Hz in the reference interpreter (its GPU timings are not meaningful yet: timestamps are encode-time).
- New: typed buffer SRV/UAVs (texture-buffer views) and UAV counters, `ResizeBuffers`/`ResizeBuffers1`/`ResizeTarget`, MSC compatibility flags (bounds checks, min-LOD clamp, LOD bias, no NaN/Inf fast math), RTVs whose format differs from the resource (cached Metal views), honest per-format typed-UAV-load support, winedbg disabled in the test bottle.
- New tests: `typedtest` (typed views + counters), `bctest` (BC1 decode via Load), `packtest` (f32tof16/f16tof32 and R11G11B10 packing), `gathertest` (per-component gathers), `ldstest` (several groupshared arrays), BC1/BC3 round trips in `heapstest`. Suite 22/22.
- Debugging inside a real app: shader dump/replace/skip by hash, copy verification, texture dumps at the capture frame (see NOTES.md, "Debug switches").
