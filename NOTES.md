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
- **Working:** root signatures (RTS0, deserializers), graphics + compute PSOs via MSC; DXBC (SM 4/5) via dxilconv built for macOS (`research/dxilconv.md`); descriptor heaps in MSC's `IRDescriptorTableEntry` format; every root parameter kind; textures 1D/2D/3D/cube/arrays/MSAA with views; samplers; committed + placed resources and heaps; all copy kinds; draws/indexed draws/dispatches; bundles; queries (timestamps are GPU timestamps from a device-wide MTL4CounterHeap ring, written at command-buffer level after earlier work and resolved into the query buffer; GetTimestampFrequency is the GPU's 24 MHz on Apple silicon; occlusion counts samples through Metal visibility results); single-argument ExecuteIndirect (with count buffers); UAV clears (built-in Metal kernels); DXGI 1.6.
- **Samples:** Microsoft's D3D12 HelloWorld samples (Triangle, Texture, ConstBuffers, FrameBuffering, Bundles) render correctly (`tools/build-samples.sh`, checked by `tools/run-tests.sh` through frame captures).
- **Debug switches:** `M4DX_CAPTURE_FRAME=N M4DX_CAPTURE_PATH=x.bmp` (back-buffer capture; decodes RGBA8/BGRA8/RGB10A2/RGBA16F), `M4DX_DUMP_REFLECTION=1` (MSC reflection, tagged with the shader hash), `M4DX_TRACE=1` (dispatch trace with shader hash, buffer→texture copies, pipeline/RTV format mismatches). Perf: `M4DX_STATS=1` (every 2 s: calls, CPU ms and max per entry point: submit, present, PSO creation, MSC, fence waits, residency commits; encoder, barrier and commit counts: encoders − barriers = barriers saved), `M4DX_BARRIERS=full|novis|none|always` (measurement only: `none` gives wrong results; `always` is the full barrier before every encoder from before P5), `M4DX_SIGNAL_FLUSH=1` (experiment: before each queue Signal, a command buffer that waits for the queue's earlier work with Device visibility; tests cross-queue/CPU-fence visibility, e.g. HZD's copy queue), `M4DX_TRACE_VIEW=1` (Metal view geometry). Shader cache: MSC conversions are cached on disk under `M4DX_SHADER_CACHE` (default `~/Library/Caches/M4DX/msc`, `0` disables), keyed on the MSC dylib identity, flags, options, root signature and DXIL.
  - Shaders by hash (FNV-1a of the app's bytecode): `M4DX_SHADER_DUMP=dir` writes `<hash>.bin`; `M4DX_SHADER_REPLACE=dir` loads `<hash>.bin` from there instead (compile a modified HLSL with DXC to bisect inside a real app); `M4DX_SKIP_SHADERS=h1,h2` drops draws/dispatches that use them.
  - `M4DX_VERIFY_COPIES=1` reads back every buffer→texture copy after its submit and, at the capture frame, checks all of them again. `M4DX_DUMP_TEXTURES=dir` (with `M4DX_DUMP_SIZE=WxH`) dumps every live 2D texture of that size at the capture frame. `M4DX_SYNC=1` waits for each submit.
- **vkd3d-proton tests:** `tools/run-vkd3d.py <dir with d3d12.exe> out.csv native.csv [-k regex]`. M5 Max (macOS 27.2.1, CrossOver 26.3) at #117 (destruction notifier, wire v26): 526/599 pass, **473 of the 529 natively-passing** (`tests/results/vkd3d_m5max_2026-12-04-dnotify.csv`; at #110 it was 519 and 466, `vkd3d_m5max_2026-12-04-0cbe3ce.csv`; why the other 56 fail: `research/vkd3d_known_limits.md`; at #58 it was 460/599 and 412, `vkd3d_m5max_2026-12-04.csv`; M2 Pro at #23: `vkd3d_m2pro_2026-12-04.csv`). A few tests time out only under `-j 8` load. The binaries come from the PC session's draft release `win-tests-20261204` (collaborators only; keep it a draft). **Crashes must never show a window** (they used to pile up Wine dialogs on the desktop): a test bottle needs `HKLM\Software\Microsoft\Windows NT\CurrentVersion\AeDebug` `Auto`=1 (no "Exception raised, debug it?" prompt) *and* `HKCU\Software\Wine\WineDbg` `ShowCrashDialog`=0 (no "Program Error" window): winedbg then writes the backtrace to the log and exits. `tools/run-in-bottle.sh` sets `ShowCrashDialog`=0 once per bottle; set `Auto`=1 by hand (`tools/run-in-bottle.sh reg add ...`). Keep `tools/bottle-watchdog.sh` running during test sessions: it kills winedbg and any program of the test bottle older than 120 s.
- **MiniEngine ModelViewer (Sponza) renders correctly** (MSVC-built binary from the PC session). It needed: d3d12.dll ordinals, atomics only on R32 int textures, the full vertex-format table, depth-aware DSV formats, typed buffer views + UAV counters, ResizeBuffers, and UAV_TYPED_LOAD reported only for formats Metal can read_write (R32/RGBA32/RGBA16/RGBA8/R16/R8 families; MiniEngine otherwise read garbage from R11G11B10). The "noisy textures" seen earlier were our capture hook decoding the R10G10B10A2 back buffer as 8-bit.
- **GS/HS/DS (branch `gs-tess`):** pipelines with any of them become MSC mesh pipelines: every stage is compiled with
  emulation on, vertex fetch is MSC's synthesized stage-in function, the HS links into the object stage and the
  tessellator + DS (or MSC's pass-through GS) into the mesh stage. Draws use `src/unix/src/gsemu.rs`, a port of the
  runtime header's `IRRuntime4Draw*Emulation` arithmetic (Apache-2.0, Apple's notice kept; text in `LICENSES/`).
  Vertex buffers go as an `IRRuntimeVertexBuffers` array at table slot 6, draw params/info at 4/5. *Undocumented:*
  hull and domain shaders read the root arguments from slot 3 (`kIRArgumentBufferHullDomainBindPoint`), so we bind the
  top-level argument buffer at both 2 and 3. Tessellated draws also need MSC's tessellator lookup tables at slot 7
  (`kIRRuntimeTessellatorTablesBindPoint`, `IRRuntimeLoadTessellatorTables`): build.rs extracts them from the MSC
  install's `ir_tessellator_tables.h` and the device uploads them on first use. Without them only the interior of
  each patch came out (a quad at factor f gave 2(f-2)^2 triangles, not 2f^2; factor 2 gave none). D3D12 doesn't check `PrimitiveTopologyType` against HS/DS; tessellation
  pipelines always compile with the patch topology. vkd3d GS/tess/SO tests: 2 → 13 of 34 pass (M5 Max, macOS 27.2.1,
  CrossOver 26.3). Open: SV_RenderTargetArrayIndex from the GS (layered rendering, ps_layer), primitive IDs through
  emulation, GS/topology-mismatch validation, stream output (MSC has none; the quad/line/tesslevel tests read their
  results through SO), emulated ExecuteIndirect draws. Asahi's honeykrisp (Mesa, MIT) runs GS/tess as compute passes
  and does transform feedback there: a reference for SO and the edge cases MSC's emulation lacks.
- **Stream output** (`src/unix/src/so.rs`, `dxc.rs`; Matteo's decision B1, 2026-12-04: our own SO, not MSC's private
  SO symbols). For an SO pipeline whose last pre-raster stage is a VS, PSO creation generates a pass-through GS in
  HLSL from the VS output signature and the SO declaration, compiles it with Microsoft's dxcompiler
  (`libdxcompiler.dylib`, built by `tools/dxilconv/build.sh`; `$M4DX_DXC_PATH` or the toolchain path), and runs it
  through MSC's GS emulation. SO buffers (u0–u3), filled sizes (u4–u7), a per-draw info buffer (u8) and the index
  buffer (u9) are root UAVs in register space 0x7fff0000 of a derived root signature. Primitive `pid` stores at
  `filled + pid * verts * stride` when the whole primitive fits; after each draw a 1-thread kernel (`so_update`)
  advances BufferFilledSize. Instanced draws and indexed strips take slots from an atomic counter instead (SV_PrimitiveID
  restarts per instance; strip cuts drop primitives, because MSC's emulation assembles strips from the raw index
  range), and `so_update` then uses that count. Emulated ExecuteIndirect is a slow path (copy, commit, wait, direct
  draws). After tessellation the generated GS reads the DS outputs, takes its input primitive from the HS's
  PSV0 (tessellator output primitive), and counts slots atomically (SV_PrimitiveID numbers patches there).
  SO statistics (stream 0) are per-list GPU counters the update kernel advances; BeginQuery snapshots them
  and EndQuery stores the difference. Not yet: SO after an application GS (logged and ignored), streams 1-3
  statistics (read 0).
  *MSC finding:* the runtime header's `IRRuntimeCalculateDrawInfoForGSEmulation` stores the draw's instance count in
  `gsInstanceCount`, but the object shader launches that many mesh threadgroups per batch (SV_GSInstanceID), so an
  instanced N-instance draw ran the GS N times per primitive. `gsemu.rs` passes the GS's `[instance(n)]` count.
  Also: indexed draws with no index buffer read index 0, and `DXGI_FORMAT_UNKNOWN` indices are 16-bit (as native).
- **Interfaces (PE), up to Device10 / GraphicsCommandList7:** QueryInterface answers every version (stubs: `tools/gen_stubs.py ... ID3D12Device10 ... ID3D12GraphicsCommandList7 ...`). On top of #47: `CreateCommittedResource2`, `CreatePlacedResource1`, `CreateReservedResource1`, `CreateCommandQueue1`, `GetResourceAllocationInfo2`, `GetCopyableFootprints1` (DESC1 → DESC), `MakeResident`/`Evict` → S_OK, `CheckDriverMatchingIdentifier` → UNRECOGNIZED, `SetBackgroundProcessingMode`, `SetProtectedResourceSession(NULL)`. Ray tracing, mesh, VRS, enhanced barriers: logging stubs.
- **`M4DX_NULL_PS`** (PE, `CreateGraphicsPipelineState`): `1`/`all` replaces every pixel shader, or a comma list of shader hashes (FNV-1a as in `M4DX_SHADER_DUMP`) only those, with a null shader from `src/d3d12/null_ps.h` (float4(0) to the PSO's render-target count, 2 for dual-source blending; no inputs, no resources, no discard). Root signature, VS and attachments stay the same: frame(baseline) − frame(null) = fragment cost. Regenerate the header with `tools/gen_null_ps.py <dxc>`.
- **Resolves:** AVERAGE colour resolves use Metal's resolve store action, through views in the resolve format (sRGB decodes/encodes). MIN/MAX and every depth or stencil resolve run as a full-screen draw reading each sample (`src/unix/src/resolve.rs`; Metal only averages colour and does sample 0/min/max for depth). The resolve's `mode` carries 0x100 for the stencil plane.
- **Sync (P5 step 1, `queue.rs` `Sync`):** every encoder used to start with an All→All barrier with device visibility, and D3D12 barriers were ignored. Per command list (in `Interp`, so it carries over to encoding at Close), dispatch and render-pass encoders now wait only for: D3D12 barriers recorded since the last barrier (stages from the transition states, `state_stages`; UAV, aliasing and COMMON → All), the first encoder of the list, or a render pass whose attachments an earlier, unsynchronised pass wrote (D3D12 orders RT/DSV writes without barriers). Copies, UAV clears, resolves and M4DX's own passes (ExecuteIndirect kernels, so_update, queries, predication) keep full barriers on both sides: our own tests copy and then use the data without a barrier, and drivers tolerate it; relaxing copies made the suite fail at random. **Metal 4 barrier semantics (bit us in #73–#79):** a *consumer* barrier (`barrierAfterQueueStages:beforeStages:`) orders only the commands after it *in its own encoder*, for the stages that encoder runs; a *producer* barrier (`barrierAfterStages:beforeQueueStages:`, at the end of an encoder) makes all later queue work wait for that encoder. So a D3D12 barrier is applied as: the next encoder takes the consumer barrier for the stages *it* runs (compute: Dispatch/Blit, render: V/O/M/F/Tile), the rest stays pending for the next encoder of the other kind, and that encoder ends with a producer barrier so everything after it is ordered too (HZD: dispatch writes a VB, UAV→VCB, another dispatch, then a draw; the draw had no barrier and objects flashed). Consecutive dispatches share one compute encoder (`Interp.cenc`); a barrier between them is a queue barrier *plus* an encoder barrier (Dispatch→Dispatch): *a queue barrier inside an encoder does not order the dispatches before it in that encoder* (our computetest: the dispatch after a UAV barrier read stale data with only the queue barrier). Buffer copies and buffer↔texture copies use the same open compute encoder as dispatches (still fully ordered: queue barrier plus a Dispatch|Blit encoder barrier, instead of a new encoder). Barriers recorded inside an open render pass take effect there: a queue barrier for the draws after it, plus a Fragment→Fragment encoder barrier when they need earlier fragment work of the same pass; when vertex/object/mesh stages need fragment results (UAV barriers among them) the pass ends instead, since Metal ignores Fragment→Vertex inside one render encoder. Step 2: compare each list's first accesses with the queue's last writes at submit (the A interface's hazard summary) instead of the list-start barrier.
- **GPU errors** from commit feedback are logged (`m4dx: GPU error <code>: ...`, first 20). Command lists longer than 8192 records are split into several command buffers between encoders: vkd3d's 65536-resolve test otherwise hit the GPU watchdog (MTL4CommandQueueError 1, timeout) and lost the whole buffer silently.
- **Known gaps:** typed buffer views whose first element isn't 16-byte aligned (Metal aligns texture-buffer views and MSC 4.0b3 ignores the pad: logged as a stub), MSC's f32tof16 truncates instead of rounding to nearest (1 ulp), ExecuteIndirect signatures that change VB/IB per command (root constants and root descriptors work since #40), predication is a slow path (each SetPredication commits and waits for the GPU to read the predicate; fine for tests, costly for games that predicate per object: a GPU-side version would turn predicated draws/dispatches into indirect ones), ID3D12PipelineLibrary (CreatePipelineLibrary returns DXGI_ERROR_UNSUPPORTED; the vkd3d test then crashes on its own NULL), antialiased lines, texel buffer views beyond Metal's limit (2^29 R8/R8G8), MSC segfaults on some shaders (convert in a helper process?).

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
