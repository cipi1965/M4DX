# DXMT: architecture map (input for Q1, Q4, Q6)

Studied 2026-12-03 from `~/Developer/_ref/dxmt` (shallow clone of https://github.com/3Shain/dxmt @ `0060b56`, 2026-12-03). The wiki was cloned to the scratchpad from https://github.com/3Shain/dxmt.wiki.git. Paths below are relative to the clone. **UNVERIFIED** marks inference that was not confirmed in code or by running it. Licence facts are in `licenses.md`.

## 0. Headline findings (read these first)

1. **DXMT already has a D3D12 front end**, behind meson option `enable_d3d12` (off by default):
   - `src/d3d12/`: 30 files, ≈11.9k lines.
   - Commits since 2026-06-29, plus a stub from 2025-07; "D3D12 implementation, part 1..11" PRs; latest d3d12 commit 2026-11-27.
   - Written by the DXMT author (Feifan He, now "for CodeWeavers").
   - It has: device, queues, allocators, command lists, root signatures, descriptor heaps, placed resources, graphics/compute/GS/tessellation PSOs, ExecuteIndirect (incl. a mesh-shader fallback for GS/TS), occlusion queries and a swapchain.
   - It is **not** in CrossOver 26.3. CrossOver's `lib/dxmt/x86_64-windows/` has only d3d10core, d3d11, dxgi, nvapi64, nvngx and winemetal.
2. **No Metal 4 anywhere.** `grep -ri "MTL4\|Metal4"` over `src/` finds nothing. DXMT is Metal 3 (plus `MTLResidencySet`, macOS 15). The DXMT 1.0 plan (issue #151, 2026-04-21) lists "**Metal 4 Backend**" under *post-1.0, no plan to work on until 1.0 is ready*.
3. **DXMT's D3D12 path does today what our plan criticises D3DMetal for:**
   - `ResourceBarrier()` is a no-op: "in the initial implementation, we force synchronize everything and ignore barriers" (`src/d3d12/d3d12_command_list.cpp:1307`).
   - Every encoder in `ExecuteCommandLists` waits on and updates **one queue-wide `MTLFence`** (`fence_`, `src/d3d12/d3d12_command_queue.cpp:43,145,261-402`). That is a linear fence chain.
   - The D3D11 path is far more advanced (per-resource dependency tracking, encoder reordering and merging, §4).
4. **airconv now converts DXIL as well as DXBC** (`src/airconv/dxil_converter.cpp`, `nt/dxil_converter_base.cpp`; commit "feat(d3d12): pass dxil shader to airconv", 2026-10-22).
   - Coverage: 123 of the 273 DXIL opcodes defined in `nt/dxil_constants.hpp` have a `case` (counted with grep). That includes wave/quad ops.
   - It has **no SM 6.6 dynamic resources** (`CreateHandleFromHeap`/`AnnotateHandle`), no mesh-shader ops and no ray tracing.
5. **CrossOver's Wine is x86_64-only.** `lib/wine/x86_64-unix`, plus `i386-windows` for WoW. DXMT's shipped `winemetal.so` is a 24 MB **x86_64** Mach-O, so the unix side runs **under Rosetta 2**.
   - I checked that Metal 4 works from x86_64: a scratch probe (not in the repo) built `-arch x86_64` created `MTL4CommandQueue`, `MTL4CommandAllocator`, `MTL4CommandBuffer`, `MTL4ArgumentTable` and `MTL4Compiler`, and committed a compute encoder. arm64 gave the same result.
   - Side note: the probe reports the GPU as **"Apple M5 Max"**, not the M2 Pro that PLAN.md states. Re-check the machine facts in PLAN §7.

## 1. Directory layout

| Path | Lines (approx.) | Role |
|---|---|---|
| `meson.build`, `meson.options`, `build-win32.txt`, `build-win64.txt`, `build-arm64ec.txt` | | Build; mingw cross files (`x86_64-w64-mingw32-*`, `arm64ec-w64-mingw32-*` with `-marm64x`) |
| `src/winemetal/` | 9.6k | **The bridge.** PE side: `winemetal.dll` (`winemetal_thunks.c`, `airconv_thunks.c`, `main.c`, API header `winemetal.h`, C++ wrapper `Metal.hpp`). Unix side: `unix/winemetal_unix.c` (3.5k lines of ObjC), `unix/cache.c` (sqlite shader cache) |
| `src/nativemetal/` | | Native-macOS build of the same bridge. `WINE_UNIX_CALL` becomes a direct function-table call (`src/winemetal/wineunixlib.h`), so the D3D code can run without Wine (useful for tests) |
| `src/dxmt/` | 12.5k | Backend core shared by D3D11 (and partly D3D12): command queue and chunks, `ArgumentEncodingContext` (encoder list, fences, merge optimizer), ring allocators, staging, presenter, formats, dependency tracking, shader cache, HUD, MetalFX scaler |
| `src/d3d11/`, `src/d3d10/` | 19k / 3k | D3D11/10 front ends (DXVK-style) |
| `src/d3d12/` | 11.9k | D3D12 front end (§9) |
| `src/dxgi/` | 1.7k | DXGI factory, adapter, output (shared by D3D11 and D3D12) |
| `src/airconv/` | 28k | DXBC/DXIL → AIR compiler on LLVM 15 (§6) |
| `src/util/` | 6.7k | COM helpers, logging, config, wsi (win32/darwin/headless), threads; DXVK-derived (`dxvk.LICENSE`, zlib) |
| `src/nvapi`, `src/nvngx` | | Vendor shims (DLSS → MetalFX) |
| `libs/DXBCParser/` | | Microsoft DXBC container parser (MIT) |
| `include/native/` | | Windows/DirectX headers for the native build (submodule `mingw-directx-headers`) |
| `tests/dx11/` | | D3D11 sample programs (no D3D12 tests) |

## 2. PE/unix split and the `winemetal` bridge

**Mechanism: a standard Wine unixlib.**
- `winemetal.dll` is a PE DLL built with mingw. It is linked against Wine's `winecrt0`, `ntdll` and `dbghelp` (from `-Dwine_build_path` / `-Dwine_install_path`) and post-processed with `winebuild --builtin` (`src/winemetal/meson.build`).
- `DllMain` calls `__wine_init_unix_call()` (`src/winemetal/main.c`).
- Each exported function fills a parameter struct and calls `WINE_UNIX_CALL(code, &params)` → `__wine_unix_call_dispatcher(__wine_unixlib_handle, code, args)` (`src/winemetal/wineunixlib.h:308-313`).
- The unix side, `winemetal.so` (a native Mach-O, `-ObjC`, `src/winemetal/unix/meson.build`), has a table of `NTSTATUS fn(void *params)` entries (`__wine_unix_call_funcs`, end of `unix/winemetal_unix.c` ≈ line 3230).
- The .so links Metal, MetalFX, QuartzCore, Cocoa, ColorSync and sqlite3, plus `winemac.so` and `ntdll.so` directly.

**Granularity.**
- There are about 133 exported `WINEMETAL_API` functions (`winemetal_thunks.c`), mostly **one thunk per Metal method**: `MTLDevice_newBuffer`, `MTLCommandBuffer_commit`, `NSObject_retain` and so on.
- Objects cross as opaque `obj_handle_t` (uint64, the raw ObjC pointer).
- Structs carry pointers as `WMTMemoryPointer`, which has an extra `high_part` on i386, so the same unix .so serves 32-bit WoW callers.
- **Hot-path batching:** encoders are not driven call by call. The PE side builds a **linked list of command structs** (`struct wmtcmd_base { uint16_t type; …; WMTMemoryPointer next; }`, `winemetal.h:903`), with `wmtcmd_render_*`, `wmtcmd_compute_*` and `wmtcmd_blit_*` types (`enum WMTRenderCommandType`, `winemetal.h:1182`).
- That list goes over in **one unix call per encoder**: `MTLRenderCommandEncoder_encodeCommands(encoder, cmd_head)` and its compute/blit versions (`winemetal_thunks.c:380-396`). The unix side walks the list and issues the ObjC calls (`unix/winemetal_unix.c:663…`).
- Draw calls therefore cost one thunk per *encoder*, not per draw. This matches what our plan asks for ("no per-call thunks").

**Data that crosses:**
- handles;
- small parameter structs (render pass info `WMTRenderPassInfo`, pipeline descriptors, layer props);
- pointers to PE-side command lists.
- Bulk memory is shared: Wine x86_64 PE and unix code share one address space, so a `MTLBuffer.contents` pointer is directly usable PE-side. The 32-bit path relies on `high_part` / WoW64 mapping (UNVERIFIED in detail).
- **Shader compilation also crosses:** `airconv_thunks.c` → `thunk_SM50Initialize` / `thunk_SM50Compile*`. airconv (LLVM) is linked into the unix `winemetal.so`, so the DXBC/DXIL bytes are passed by pointer and compiled natively.

## 3. Getting a CAMetalLayer for a Wine HWND

- `WMT::CreateMetalViewFromHWND(hwnd, device, &layer)` is called from `src/d3d11/d3d11_swapchain.cpp:135` and `src/d3d12/d3d12_swapchain.cpp:176`. It is implemented by `_CreateMetalViewFromHWND` in `src/winemetal/unix/winemetal_unix.c:1685-1720`.
- It resolves winemac.drv internals at runtime with `dlsym(RTLD_DEFAULT, …)`:
  - **Preferred:** the exported struct `macdrv_functions` (fields `get_win_data`, `release_win_data`, `macdrv_view_create_metal_view`, `macdrv_view_get_metal_layer`, `macdrv_view_release_metal_view`, …; layout copied at `winemetal_unix.c:1656-1681`).
  - **Fallback:** the individual symbols `get_win_data`, `macdrv_view_create_metal_view`, etc.
- It then does `get_win_data(hwnd)->client_cocoa_view` → `macdrv_view_create_metal_view(view, device)` → `macdrv_view_get_metal_layer(view)`. These are the same helpers winemac uses for its own Vulkan/MoltenVK surfaces.
- **Patch needed?**
  - Upstream Wine builds winemac with hidden visibility, so the symbols must be exported. The wiki ("Device-System-Runtime-Specifications") says to add `__attribute__((visibility("default")))` or build without `-fvisibility=hidden`.
  - **CrossOver already exports `macdrv_functions`**: `nm -gU …/CrossOver/lib/wine/x86_64-unix/winemac.so` shows `D _macdrv_functions` (CrossOver 26.3). **No patch is needed for CrossOver.**
  - The struct layout is a private ABI. Our copy must match the CrossOver version (DXMT copies only the leading fields it uses).
- Presentation:
  - `MetalLayer_setProps`/`getProps` (`WMTLayerProps`: device, contents_scale, drawable size, opaque, `display_sync_enabled`, framebuffer_only, pixel format; `winemetal.h:1767`);
  - `MetalLayer_nextDrawable`; `MTLCommandBuffer_presentDrawable` / `presentDrawableAfterMinimumDuration` (`src/dxmt/dxmt_presenter.cpp:159`, `src/d3d12/d3d12_command_queue.cpp:479`).
  - There are also hooks for window/view changes and a Developer-HUD bridge.

## 4. Command buffer / encoder lifecycle; deferred recording and encoder merging (D3D11 path, `src/dxmt`)

**Deferred recording.**
- The D3D11 immediate context records **C++ lambdas** into a `CommandChunk` (`emitcc`, `src/dxmt/dxmt_command_queue.hpp`). There are 32 chunks in a ring (`kCommandChunkCount`). Each chunk has a 4 MB CPU heap and a 4 MB GPU argument heap (`kCommandChunkCPUHeapSize`/`GPUHeapSize`, `dxmt_context.hpp:44`).
- On flush, a dedicated **encoding thread** (`CommandQueue::EncodingThread`) replays the lambdas into an `ArgumentEncodingContext`. That builds a **linked list of `EncoderData`** (Render, Compute, Blit, Clear, Resolve, Present, SignalEvent, WaitForEvent, SampleTimestamp, upscale…), each with its `wmtcmd` list.
- `flushCommands()` (`dxmt_context.cpp:864`) then optimizes the list and emits Metal encoders into a single Metal 3 command buffer.
- A second thread (`WaitForFinishThread`) and a shared-event listener track completion.

**Encoder optimizer (already a small "frame planner").**
- In `flushCommands`, each Render/Clear encoder is moved towards later encoders using `checkEncoderRelation` (`dxmt_context.cpp:1276`):
  - **Clear → Render:** the clear becomes `LoadActionClear` on a matching attachment, and the clear encoder is removed.
  - **Render → Clear:** the earlier render pass's store becomes `DontCare`.
  - **Render → Resolve:** becomes `StoreAndMultisampleResolve`.
  - **Render + Render, same attachments** (`isEncoderSignatureMatched`) and the later pass's vertex stage does not wait on the earlier pass's fragment output: the passes are **merged**, splicing the command lists and combining fence sets.
  - Encoders without a data dependency (`hasDataDependency`) are swapped so merges can happen across them.
- Statistics: `render_pass_optimized`, `clear_pass_optimized`, `resolve_pass_optimized`.

**Hazards.**
- Since PR #73 (2025-06, "Resource Synchronization"), all resources are created `HazardTrackingModeUntracked` (`dxmt_buffer.cpp:173`). DXMT tracks hazards itself (`dxmt_deptrack.*`), with last-writer/readers per resource and "lanes & parity" to bound the fence count.
- It uses a **pool of `MTLFence`s** (`fence_pool_`, `dxmt_context.cpp:68`), with separate pre-raster and fragment wait/update sets (`fence_wait_vertex` vs `fence_wait`, `dxmt_context.cpp:966-1052`) and `collectAndSimplifyWaits` to drop redundant waits.
- This is the D3D11 equivalent of our planned hazard tracker (PLAN §3.4) and planner (§3.7), on Metal 3 fences.

## 5. Upload / staging ring

- `RingBumpState<Allocator, BlockSize>` (`src/dxmt/dxmt_ring_bump_allocator.hpp`) is a FIFO of blocks, bump-allocated per sequence id. A block is recycled once the GPU-coherent sequence id passes its last use, and is freed after `kStagingBlockLifetime = 300` seqs.
  - Block size: 32 MB default; 2 MB for deferred contexts.
  - Block allocators: `StagingBufferBlockAllocator` (shared, write-combined, untracked), `GpuPrivateBufferBlockAllocator`, `HostBufferBlockAllocator`.
- Instances in `CommandQueue` (`dxmt_command_queue.hpp:189-193`):
  - `staging_allocator` (uploads);
  - `copy_temp_allocator` (GPU scratch);
  - `argbuf_allocator` (per-chunk argument buffers);
  - `cpu_command_allocator` (command memory);
  - `reftracker_storage_allocator`.
- D3D12 reuses `RingBumpState` for copy temporaries in `MTLD3D12CommandAllocatorImpl` (`d3d12_command_allocator.hpp`). It has its own CPU heap (spilling to `spilled_cpu_heap_`) and a GPU heap buffer per allocator, which matches D3D12 allocator semantics.
- `dxmt_staging.*` and `dxmt_dynamic.*` handle D3D11 Map/Discard renaming.

## 6. airconv (DXBC/DXIL → AIR via LLVM)

**Structure (`src/airconv/`):**
- **Front ends:**
  - DXBC: `dxbc_converter*.cpp`, `dxbc_instructions.cpp`, `dxbc_signature.cpp`, using `libs/DXBCParser`; GS and tessellation emulation in `dxbc_converter_gs.cpp` and `dxbc_converter_ts.cpp`.
  - DXIL: `dxil_metadata*.cpp` parses `dx.entryPoints` etc. The DXIL bitcode (LLVM 3.7 dialect) is read with LLVM 15's own `parseIR` (`dxil_metadata.cpp:399`). `dxil_converter.cpp` handles signatures and IO; `nt/dxil_converter_base.cpp` (3.1k lines) translates `dx.op.*` calls in `EmitDxilOp`.
  - `dxbc_converter.cpp:955`: if the DXBC container holds a `DXIL` part, it goes to `dxmt::dxil::initialize`.
- **Back end:** `nt/air_builder.cpp` (AIR intrinsics and types), `air_signature.cpp` (AIR function metadata), `air_vertex_puller.cpp` (vertex fetch), `metallib_writer.cpp` (writes the metallib container itself, without `metallib`/`xcrun` at runtime), and transforms (`lower_16bit_texread`, `simdgroup_implicit_membarrier`). Helper Metal shaders (tessellation, msad, samplepos) are precompiled to AIR at build time and embedded.
- **Binding:**
  - D3D11: `dxbc_binding_sm50.cpp`.
  - D3D12: `dxbc_binding_rootsig.cpp`, `dxbc_root_signature.hpp`. The shader takes the root signature as a struct pointer argument per table. Descriptor tables are loaded as `{handle, i64, i64, i64}` descriptor records from the table's GPU address. This is DXMT's own layout, not MSC's.
- **Build:** a static lib against **LLVM 15.0.7 exactly** (`docs/DEVELOPMENT.md`). It is linked into the unix `winemetal.so`. A CLI `airconv` is also built (`airconv_cli.cpp`).
- **Reusability for DXIL:**
  - Good for SM 6.0–6.5 graphics and compute (wave/quad ops, 16-bit, Dot4 are present).
  - Missing: SM 6.6 heap-indexed resources (`CreateHandleFromHeap`, `AnnotateHandle`), mesh and amplification shaders, ray tracing, most of the 273 opcodes. Barycentrics/pack ops are not seen (grep).
  - The LLVM-15 pin and the x86_64 unix side (Rosetta) make it heavy: about 24 MB in `winemetal.so`.
  - A future refactor to `dxbc-spirv` (doitsujin) as the middle end is a DXMT 1.0 candidate (issue #151).
  - By contrast, MSC is Apple's own DXIL→AIR compiler with full SM 6.x coverage, but it is closed and imposes the top-level-argument-buffer binding model (Q3).

## 7. Build system

- **meson ≥ 1.3**, C++20. The cross build makes the PE DLLs with mingw (`build-win64.txt`: `x86_64-w64-mingw32-gcc/g++`; CI uses `llvm-mingw-20260908-ucrt-macos-universal`). It makes the unix `.so` with native Apple clang through meson's `native: true` targets, passing `-arch x86_64` or `arm64` according to the PE cpu family (`meson.build`: `native_compiler_arch`).
- Requirements (`docs/DEVELOPMENT.md`):
  - LLVM 15.0.7 built for the **same arch as the unix side** ("For a Cross Build, you most likely want x86_64");
  - Xcode 16+ with the Metal toolchain (`xcrun metal` builds the embedded AIR);
  - a Wine 8+ build or install tree for winecrt0, ntdll, winebuild, `winemac.so` and `ntdll.so` (`-Dwine_build_path`/`-Dwine_install_path`). CI uses a prebuilt `3Shain/wine` v8.16 tarball and, for ARM64EC, wine-11.2.
- Commands:
  - `meson setup --cross-file build-win64.txt -Dnative_llvm_path=… -Dwine_build_path=… build && meson compile -C build`.
  - 32-bit: `build-win32.txt`; it needs the 64-bit unix .so.
  - Options: `wine_builtin_dll` (default true), `enable_d3d12`, `enable_nvapi`, `enable_nvngx`, `enable_tests`, `build_airconv_for_windows`.
- With `wine_builtin_dll=true`, every DLL is post-processed with `winebuild --builtin` and installed to `x86_64-windows`/`i386-windows`. The `.so` goes to `<cpu>-unix` (`src/winemetal/unix/install.sh`).

## 8. Installation into Wine / CrossOver

From the wiki page "DXMT-Installation-Guide-for-Geeks" and CrossOver strings.

**Plain Wine, builtin build (the CI artifacts):**
- `winemetal.so` → `<wine>/lib/wine/x86_64-unix/`;
- `winemetal.dll` → `<wine>/lib/wine/x86_64-windows/` **and** `<prefix>/drive_c/windows/system32/`;
- `d3d11.dll`, `dxgi.dll` (`d3d10core.dll`) → `<wine>/lib/wine/x86_64-windows/`;
- these must **not** be overridden to `native,builtin`.

**Plain Wine, native build (`-Dwine_builtin_dll=false`):**
- d3d11/dxgi/d3d10core go to the prefix's `system32` with `WINEDLLOVERRIDES="dxgi,d3d11,d3d10core=n,b"`;
- `winemetal.dll` and `.so` must still go into Wine's lib dir.
- The bridge DLL is always a *builtin* with a unixlib. Wine attaches unix libraries to builtin modules found on its DLL search path, so the `.so` must live in Wine's lib dir or a `WINEDLLPATH` dir. That rule is UNVERIFIED in Wine source, but consistent with the guide.

**CrossOver 25+:**
- DXMT lives in `CrossOver.app/Contents/SharedSupport/CrossOver/lib/dxmt/{x86_64-windows,i386-windows,x86_64-unix}`.
- CrossOver's `ntdll.so` contains the strings `CX_GRAPHICS_BACKEND`, `CX_ACTIVE_GRAPHICS_BACKEND`, `lib/dxmt`, `lib/dxvk`, `WINEDLLPATH`, "using %s as the graphics backend", and "%s found in WINEDLLPATH but not a builtin, ignoring".
- So the per-bottle graphics-backend setting **prepends `lib/dxmt` to `WINEDLLPATH`**, and only *builtin-marked* DLLs found there are used. This is inferred from strings (UNVERIFIED in behaviour).
- The wiki's only CrossOver advice is to overwrite the files in `lib/dxmt` inside the app, which needs the user's OK under our rules. CrossOver's `cxcompatdb.so` also carries per-game "graphics backend hacks".

## 9. D3D12 status in DXMT (`src/d3d12/`)

**Design.**
- `MTLD3D12CommandAllocatorImpl` owns CPU and GPU heaps.
- `ID3D12GraphicsCommandList` records PE-side straight into `EncoderData` / `wmtcmd` lists. Its own `d3d12_command_encoder.hpp` defines Clear/Render/Blit/Compute/Resolve/OcclusionQueryResolve. The list tracks pass boundaries ("refactor(d3d12): track pass boundary in command list", 2026-11-19).
- `ExecuteCommandLists` (`d3d12_command_queue.cpp:211`) walks each list's encoder chain and creates Metal 3 encoders on one command buffer, waiting on and updating a single queue `MTLFence`.
- A render "prepass" compute encoder fills indirect command buffers for ExecuteIndirect and for GS/TS emulation.

**Resources.**
- Global `MTLResidencySet` per device, added to every queue (`d3d12_device.cpp:63`, `d3d12_command_queue.cpp:143`); `MakeResident` is implemented.
- Placed resources on `MTLHeap`.
- CPU descriptor handles embed the heap pointer plus an index (`EMBEDDED_DESCRIPTOR_HANDLE`, `d3d12_descriptor_heap.hpp`).
- Root arguments are encoded as a qword blob per draw (`EncodeRootArgument`); descriptor tables hold full GPU addresses. "No need to do anything" in `SetDescriptorHeaps`.

**Shaders.** DXIL and DXBC go through airconv. MSC is not used.

**Missing / stubbed** (from code and commits):
- barriers ignored;
- `ExecuteBundle` is `IMPLEMENT_ME`;
- 18 TODO/FIXME/IMPLEMENT_ME in `d3d12_command_list.cpp` alone;
- `ID3D12Device5` is stubs only (no ray tracing);
- no SM 6.6 bindless; no enhanced barriers (UNVERIFIED);
- no multi-queue overlap: a fence chain per queue, with cross-queue sync via shared events (UNVERIFIED).
- No D3D12 tests in `tests/`.
- Issue #158 (2026-05) was an outside, self-described experimental D3D12 PR by another author. It was closed, and the author's own series is the real effort.

**Activity.** Issue #261 (open) enables d3d12 in the ARM64EC CI. Expect this to land in CrossOver at some point (UNVERIFIED; no public roadmap for D3D12).

## 10. What survives a move to D3D12 + Metal 4

| DXMT piece | Survives? | Notes |
|---|---|---|
| unixlib mechanics (`main.c`, `wineunixlib.h`, `__wine_unix_call` dispatch, `WMTMemoryPointer`/i386 handling, `winebuild --builtin` build glue) | **Yes, as is** | Generic Wine plumbing |
| `CreateMetalViewFromHWND` via `macdrv_functions` / dlsym | **Yes** | Works on stock CrossOver without patches. Must track CrossOver's struct layout. |
| Presenter / CAMetalLayer props / HUD / MetalFX bridge | **Mostly** | Metal 4 presents via `MTL4CommandQueue waitForDrawable`/`signalDrawable` plus `[drawable present]`. CAMetalLayer and drawables stay Metal 3 objects. |
| "Batched `wmtcmd` list per encoder, one thunk per encoder" pattern | **Yes, as a pattern** | The command set must be rewritten for MTL4 encoders: argument tables instead of `setVertexBuffer`, `barrierAfter…`, unified compute/blit. Our planned "compact IR" can *be* this list format. |
| The ≈133 per-method Metal thunks | **Partly** | Device, resource and heap creation, events, residency sets, capture: reusable. Command buffer, queue, encoder and pipeline thunks: replace with MTL4 equivalents (`MTL4CommandAllocator`, `MTL4Compiler`, `MTL4ArgumentTable`, `MTL4CounterHeap`). |
| `RingBumpState` ring allocators | **Yes** | API-agnostic. Fits `MTL4CommandAllocator` per-frame reset. |
| `dxmt_format.cpp` (DXGI↔MTLPixelFormat tables), `dxgi/`, `util/` | **Yes** | Pure data and helpers |
| Encoder optimizer + fence pool + deptrack (`dxmt_context.cpp`, `dxmt_deptrack.*`) | **Ideas, not code** | Concepts map directly to our planner (merge same-signature passes, fold clears and resolves into load/store, swap independent encoders, pre-raster vs fragment waits). In Metal 4, `MTLFence` is replaced or supplemented by `barrierAfterQueueStages`/`barrierAfterEncoderStages`, and suspend/resume passes add new merge options. The D3D12 path should be driven by *D3D12 barriers*, not D3D11-style inferred access. |
| D3D12 front end (`src/d3d12`) | **Partly, as a reference / bootstrap** | COM objects, CheckFeatureSupport, root-signature (de)serializer, PSO desc parsing, swapchain, descriptor heap layout and ExecuteIndirect emulation could be reused. Its execution model (immediate Metal-3 encoder chain, single fence, ignored barriers) is the part we want to replace. |
| airconv | **Optional fallback** | Keep it as a secondary path for shaders MSC rejects, or for DXBC SM ≤ 5.1 (D3D12 also accepts DXBC). Its root-sig binding differs from MSC's, so having two binding conventions costs complexity. |
| Build (meson + mingw + native clang, x86_64 unix side) | **Yes** | Copy the cross-file approach. Drop the LLVM-15 dependency if airconv isn't used. |

## 11. Recommendations

**Q1: fork DXMT, or start fresh and borrow its bridge?**
**Start a fresh repo (LGPL-2.1+), copying DXMT's Wine plumbing (with attribution) instead of forking the whole tree.**
- Take: unixlib glue, the HWND→layer code, the presenter, ring allocators, formats, dxgi/util, and the meson cross-build.
- Reasons:
  - (1) Our core differentiators are the Metal-4-only command model and the submission-time planner. They replace exactly the parts that make up most of DXMT's backend (`dxmt_context`, `dxmt_command_queue`, the D3D12 queue/list), so a fork would mostly be deletion.
  - (2) DXMT's D3D12 work is moving fast upstream (11 PRs in 5 months). A fork that rewrites its execution model would diverge immediately and couldn't merge back, especially since DXMT rejects AI-generated contributions (`AGENTS.md`).
  - (3) Fresh lets us drop D3D10/11, nvapi and the LLVM-15 airconv dependency from the default build.
- Mitigations:
  - Track DXMT's `src/d3d12` as a semantic reference next to vkd3d-proton.
  - Vendor the borrowed files in a clearly marked directory (e.g. `src/wine/` with original headers) so we can sync fixes.
  - Re-evaluate in Phase 1: if DXMT ships a Metal 4 backend sooner than expected (post-1.0 in their plan), contributing the planner idea upstream (by humans) may be better than competing.

**Q4: airconv, or dxilconv → MSC?**
**Default path: DXIL → MSC. For DXBC (SM ≤ 5.1) in D3D12 PSOs: dxilconv (built from Microsoft's DXC source) → MSC.**
- This is the same pipeline D3DMetal uses: its framework ships `libdxilconv.dylib` next to `libmetalirconverter.dylib`.
- Reasons:
  - MSC covers all SM 6.x (6.6 bindless, mesh, wave, 16-bit).
  - One binding convention (MSC top-level AB) to optimise in Q3.
  - No LLVM-15 or x86_64 LLVM build in our tree.
  - MSC is legally shippable (licenses.md §1).
- Keep airconv as an **optional, off-by-default fallback**, as a git submodule or a separate unix lib, for shaders MSC fails on. Decide after measuring the failure rate on the target games.
- Caveat to measure in Phase 0/1: MSC's prologue cost (PLAN §0: about 500 extra AIR instructions per shader with `ForceTextureArray`). airconv's root-sig binding is leaner but would need our own optimisation work either way. B4 decides this, not licensing.
- Also: the MSC dylib must be loaded in the **x86_64** unix process under CrossOver. The public MSC dylib is universal, so this works. Conversion runs under Rosetta, which makes it slower: cache aggressively (Q5) and consider an arm64 helper process for offline/batch conversion later.

**Q6: loading into CrossOver without modifying CrossOver.app.** Options, in order of preference:
1. **Per-bottle `WINEDLLPATH`** pointing to our own tree `~/…/d3d12-metal-layer/dist/{x86_64-windows,i386-windows,x86_64-unix}`. Set it through the bottle's `cxbottle.conf` `[EnvironmentVariables]` or a launch wrapper. The DLLs are built `--builtin`, so CrossOver's loader accepts them ("…found in WINEDLLPATH but not a builtin, ignoring" implies builtins *are* accepted).
   - Set the bottle's graphics backend to **D3DMetal or Wine (not DXMT)**, so CrossOver's own `lib/dxmt` `winemetal.dll` doesn't shadow ours.
   - Use **our own bridge DLL name** (e.g. `winemetal4.dll`/`.so`), never `winemetal`, to avoid clashes with CrossOver's DXMT.
   - UNVERIFIED: whether CrossOver keeps a user-set `WINEDLLPATH` when it prepends `lib/dxmt`. Test first in a throwaway bottle.
2. **PE DLLs native per bottle, bridge builtin via WINEDLLPATH:**
   - `d3d12.dll` and `dxgi.dll` built as normal native PE DLLs, copied into the dedicated test bottle's `system32` (or next to the game exe), with registry `DllOverrides` (per-app `AppDefaults\<exe>\DllOverrides`, since CrossOver ignores `WINEDLLOVERRIDES`): `d3d12=native`, `dxgi=native`. Only the bridge DLL+.so needs option 1's `WINEDLLPATH`.
   - `sfstereo` already uses the native-d3d12 override in these bottles.
   - If `WINEDLLPATH` is clobbered, the bridge .so has no home outside the app → fall back to 3.
3. **Cloned app** (`~/Applications/CrossOver-D3D12M4.app`, like `CrossOver-HZD.app`): drop our files into the clone's `lib/wine/x86_64-{windows,unix}`. This doesn't touch the signed `/Applications/CrossOver.app`, but costs disk space and re-cloning on every CrossOver update.
4. Replacing files inside `/Applications/CrossOver.app`: **only with the user's explicit OK** (PLAN §2.2 Q6). Not needed.

- No winemac patch is needed in any option: CrossOver 26.3 exports `macdrv_functions`.
- First Phase-0 experiment for Q6: a trivial builtin unixlib DLL + .so (e.g. returns `MTLCreateSystemDefaultDevice().name`), loaded in a fresh test bottle via option 1, then option 2.

## Sources
- DXMT repo: https://github.com/3Shain/dxmt (files cited above); wiki: https://github.com/3Shain/dxmt/wiki (Installation Guide for Geeks; Device, System and Runtime Specifications)
- DXMT issues/PRs: #151 (1.0 plan, "Metal 4 Backend" post-1.0), #73 (resource synchronization design), #158 (external D3D12 attempt), #262 ("D3D12 implementation, part 11"), #261 (ARM64EC d3d12 CI)
- D3D12 commit history: `gh api 'repos/3Shain/dxmt/commits?path=src/d3d12'` (first stub 2025-07-08; main work 2026-06-29 → 2026-11-27)
- CrossOver 26.3 local install (read-only inspection): `lib/dxmt/*`, `lib/wine/x86_64-unix/winemac.so` (`nm`), `ntdll.so` / `cxcompatdb.so` (`strings`), `lib64/apple_gptk/external/D3DMetal.framework/Versions/A/Resources/` (contains `libdxilconv.dylib`, `libmetalirconverter.dylib`)
