# Plan: an open, game-agnostic, performance-first D3D12 → **Metal 4** translation layer (for Wine/CrossOver on Apple Silicon)

Working name: **d3d12-metal-layer**. Rename it freely.
Author of this plan: the HZD-silicon session, 2026-12-03, for a fresh Claude instance that will own the project.
**Decision (user, 2026-12-03): the layer targets Metal 4 (macOS 26+), with no Metal 3 path.**
- Verified on the target machine: `MTLGPUFamilyMetal4` is supported on the M2 Pro (macOS 27.0.1, SDK 27.2).
- `MTL4CommandQueue`, `MTL4CommandAllocator`, `MTL4CommandBuffer`, `MTL4ArgumentTable` and `MTLResidencySet` all create successfully.
- Probe: `bench/m4probe.m` (`clang -fobjc-arc -framework Metal -framework Foundation bench/m4probe.m -o m4probe`).
- Requirements: macOS 26+ and Apple Family 7+ (M1 or later; Apple documents Metal 4 for M1+, verify in Phase 0).

Read the whole file before starting. Section 0 explains *why* the project exists, with measured evidence. That evidence decides the design priorities.

---

## Why a new layer, when D3DMetal already exists?

D3DMetal (Apple's layer inside the Game Porting Toolkit, used by CrossOver) works, and it runs many D3D12 games. The problem is not that it fails. The problem is that **it leaves a lot of performance unused, and nobody outside Apple can change that**:

1. **It's closed.** D3DMetal is a proprietary binary. We can't fix it, tune it, or add optimisations; Apple's licence also forbids modifying or redistributing it. Everything we've done so far worked around it from the outside (a shim injected between D3DMetal and Metal). That shim hit its limits quickly.
2. **It's built for compatibility, not speed.**
   - To be safe with every game, it synchronises the GPU conservatively: a linear chain of fences where each step waits for the previous one.
   - It turns every D3D12 pass into a separate GPU step (render encoder) the moment it sees it.
   - It creates one compiled shader library per pipeline instead of per shader.
   These are reasonable defaults for a general-purpose layer, but expensive on Apple's tile-based GPUs.
3. **What we measured.** In HZD, with every shader in the game replaced by an empty one, D3DMetal's frame still costs **17.4 ms of a 26.3 ms frame**. Part of that is the game's geometry still being rasterized. But a pass that does nothing costs about **0.2 ms under D3DMetal vs 0.03 ms when the same pass is written directly in Metal** (`bench/b1_encoder.m`, M2 Pro), and HZD has about 100 such passes per frame. Shader optimisation can't remove that per-pass overhead; only a different translation can.
4. **What the shim can't do.** From outside D3DMetal we could only:
   - relax waits (−1.6 ms);
   - change load/store actions (no gain);
   - swap shaders.
   We cannot merge or reorder GPU passes, change how resources are bound, or plan a whole submission at once, because D3DMetal has already issued the Metal commands by the time we see them. Those are exactly the levers the measurements point to.
5. **An open layer can plan.** Ours would record the game's commands first and then, per submission, emit the fewest GPU passes and waits that are still correct. A closed, emit-as-you-go layer can't do that. This is the one design difference that matters, and it's game-agnostic: every D3D12 game on Apple GPUs pays the same structural tax.
6. **Metal 4 makes this practical now.** Metal 4 (macOS 26) was designed with the same explicit model as D3D12:
   - command allocators;
   - argument tables, the equivalent of root signatures;
   - residency sets;
   - explicit stage-to-stage barriers;
   - untracked resources;
   - explicit, asynchronous shader compilation;
   - render passes that can be suspended and resumed across command buffers, matching D3D12's multiple command lists per pass.
   A layer written directly on Metal 4 translates D3D12 almost one-to-one, instead of emulating D3D12 on top of Metal 3's implicit model. D3DMetal 3.0, as observed in HZD, still emits Metal 3-style command buffers with a fence chain.
7. **It also benefits the user's other games** (Hellblade, Satisfactory, future ports), with no dependence on Apple's release schedule or priorities.

**What D3DMetal does better, honestly:** years of compatibility fixes across hundreds of games. A new layer will take months to match even one game, and that's the main risk. Phase 0 is therefore designed as a gate. If the microbenchmarks (2.3) show that the per-pass overhead can't be reduced the way we think, the project should stop there and say so.

---

## 0. Why build this: what we measured about D3DMetal (Apple's D3D12 layer in GPTK/CrossOver)

All numbers are from Horizon Zero Dawn (HZD; Decima engine, D3D12 with root signature 1.0 / no enhanced barriers), at 1920x1200, on an M2 Pro 16-core GPU, macOS 27, CrossOver 26 / D3DMetal 3.0.
- Tools: a DYLD-injected Metal shim (`~/Developer/HZD-silicon/gpucap/hzprof.m`), Instruments Metal System Trace / GPU counters, and PIX captures of the same frames on a Windows PC.

| Finding | Number | Meaning for a new layer |
|---|---|---|
| **Frame cost with every shader emptied** (all VS/PS/CS libraries replaced by `return`) | 17.4 ms of a 26.3 ms frame | CAUTION: not a pure fixed cost. Geometry still rasterizes (vertex nulling was ineffective) and every pass still covers its pixels. See the next two rows. |
| Per-pass cost of an *empty* full-res pass under D3DMetal (labelled trace, all-null) | ~0.2 ms each, ~100 such passes per frame | — |
| **The same kind of pass on native Metal** (`bench/b1_encoder.m` on the M2 Pro: empty or constant-colour fullscreen, 1920x1200 RGBA16F) | **0.030–0.037 ms**; 3840x1200 + store 0.053 ms | Under D3DMetal a pass costs ~6x its native cost. The overhead is per pass (execution, serialization, waits), not pixel fill. Cross-check: on the M5 Max (`research/cost_model.md`) an extra encoder costs 5–8 µs fixed and 16–47 µs for a full-screen split. |
| The same experiment on the PC, D3D12 native on AMD | PS+CS null leaves 13 of 20 ms, almost all real draws | *Suggests* the structural overhead is specific to the Metal path. Not like-for-like: an immediate-mode AMD GPU has no per-pass tile setup/flush, and the PC run kept VS (PS+CS null, not all-null). Treat as supporting evidence, not proof. |
| Dropping *all* tile loads and stores frame-wide | 0 ms change | Bandwidth is not the cost. |
| Synchronisation | D3DMetal links everything with a linear fence chain: 305 render-stage waits per frame (191 before fragment, 114 before vertex), 12 command-buffer event waits, 52 commits per frame | Relaxing only the provably unnecessary waits gave **−1.6 ms**. A real dependency tracker would do this by construction. |
| Render-encoder splitting | D3D12 passes with identical targets get split wherever a UAV written by a VS is barrier'd. Shadow maps are drawn as ~6 passes per map, interleaved across maps. | A layer that *defers* command lists and plans encoders per submission can merge and reorder legally. A Metal-level shim cannot. |
| Pipeline libraries | 9,466 libraries: one per PSO, not per shader | Wasted compile time and memory, and stutter risk. Dedupe by shader. |
| Shader prologue | MSC-style top-level argument buffer + ForceTextureArray: ~500 extra AIR instructions per shader, ~50 pointer registers in hot PS | Our own binding model could feed only the used handles, at fixed offsets. |
| fp16 | Native 16-bit DXIL survives as `half`. Mechanical fp16 rewrites of the top shaders are worth ~0.5–1.5 ms. | Nice to have (an optional per-shader AIR pass), not structural. |

Conclusion: the game's frame is fine. Its *translation* is what's expensive.

**Caveat to resolve in Phase 0 (review, 2026-12-03; partly confirmed by the native-vs-D3DMetal per-pass numbers above):** the 17.4 ms may not be all per-encoder setup cost.
- Two findings above pull against each other: dropping *all* tile loads/stores changed nothing, yet per-encoder cost is said to scale with render-target area × attachment count. If bandwidth isn't the cost, the area scaling needs another explanation.
- 0.5–1.4 ms for a geometry-free render encoder is unusually high for an Apple GPU.
- Alternative hypothesis: part of that time is **GPU stall from D3DMetal's linear fence chain** (305 stage waits per frame), which Instruments can show as active time inside an encoder.
- The planner attacks both causes, so the project still stands, but the expected gain may be smaller than "2/3 of the frame". B1/B2 must separate the two (see 2.3), and the −25% goal in section 1 should be re-set from their results.

Goal of this project: a layer whose core is a **submission-time frame planner**. It records D3D12 command lists, builds a pass/resource graph at `ExecuteCommandLists`, and emits the minimum number of Metal encoders and barriers, with optimal load/store actions.

Detail sources:
- `~/Developer/HZD-silicon/NOTES.md`, `MILESTONES.md`
- the Windows worker's study: `~/Developer/HZD-pcshaders` (branch `pc-shaders`), files `pc-shaders/xlayer/README.md`, `xlayer/shadow_regroup.md`, `perframe/README.md`, `perframe/canyonnat_fixed_cost.*`

---

## 1. Goals, non-goals, success criteria

**Goals**
1. Run real D3D12 games under Wine/CrossOver on Apple Silicon with **lower GPU frame time than D3DMetal on the same machine**. Target: −25% or better on GPU-bound scenes at native resolution.
2. **Game-agnostic.**
   - No per-game code paths in the core.
   - Per-game knobs only through a config file, e.g. shader replacement packs or opt-in heuristics, with safe defaults.
3. Correct first: image output identical to D3DMetal / Windows within normal driver tolerance, and no hangs.
4. Low CPU overhead: recording plus planning must not make CPU-bound games slower than D3DMetal.
5. Low and steady frame pacing. Measure 1% lows and hitches, not only averages. No shader-compile stutter after warm-up.

**Non-goals (v1)**
- Ray tracing, work graphs, sampler feedback, tiled/reserved resources (stub them; add later if a target game needs them).
- Mesh shaders, unless a target game needs them.
- D3D11 or older (DXMT already does D3D11).
- Windows-on-ARM, iOS.

**Success ladder**: the milestones in section 4 each have an exit test.

---

## 2. Phase 0: research to kickstart (≈1–2 weeks; produce `research/*.md`, one file per item, with links and the answers)

Study the questions below before writing core code. Record facts with links. Mark anything unverified as such.

### 2.0 Metal 4 itself: primary research item, do this first
Read every `MTL4*.h` header in the SDK (`$(xcrun --sdk macosx --show-sdk-path)/System/Library/Frameworks/Metal.framework/Headers/MTL4*.h`), the Metal 4 documentation and the WWDC25 Metal 4 sessions ("Discover Metal 4", "Explore Metal 4 games", "Go further with Metal 4 games"), and Apple's Metal 4 sample code.
Write `research/metal4.md` with a D3D12 ↔ Metal 4 mapping. The starting point, to verify and complete:

| D3D12 | Metal 4 |
|---|---|
| ID3D12CommandQueue | `MTL4CommandQueue`; `commit:count:options:`; `signalEvent`/`waitForEvent` with `MTLSharedEvent`; `signalDrawable`/`waitForDrawable` |
| ID3D12CommandAllocator | `MTL4CommandAllocator` (reset per frame, like D3D12) |
| ID3D12GraphicsCommandList | `MTL4CommandBuffer` (`beginCommandBufferWithAllocator:`), with encoders created on it |
| Render pass (OMSetRenderTargets + draws) | `MTL4RenderCommandEncoder` from `MTL4RenderPassDescriptor`. `MTL4RenderEncoderOptionSuspending/Resuming` lets one pass span several command buffers, the equivalent of D3D12's parallel-recorded command lists for one pass (HZD's G-buffer is 22 lists on the same targets). |
| Dispatch, Copy*, ClearUAV, ResolveSubresource | the unified `MTL4ComputeCommandEncoder`: dispatch + copy + fill + blit-type operations in one encoder, so no separate blit encoders |
| Root signature + root parameters | `MTL4ArgumentTable` (buffer/texture/sampler bind points by GPU address/resource ID) + argument buffers for descriptor tables |
| Descriptor heaps | GPU buffers of descriptors (`MTLResourceID`s / GPU addresses); `CopyDescriptors` = memcpy |
| ResourceBarrier (UAV / transition / aliasing) | `barrierAfterQueueStages:beforeStages:visibilityOptions:` (cross-encoder), `barrierAfterEncoderStages:` / `barrierAfterStages:` (inside an encoder), `MTL4VisibilityOptionResourceAlias` for aliasing, `MTLFence` for fine-grained producer→consumer |
| Resource states / hazard tracking | none: Metal 4 resources are untracked, so the layer owns all hazards (this is what we want) |
| Residency (MakeResident/Evict, heaps) | `MTLResidencySet` (`addResidencySet` on the queue, `useResidencySet` per command buffer) |
| Placed resources / heaps | `MTLHeap` (placement), aliasing via the ResourceAlias visibility option |
| Tiled/reserved resources (later) | placement sparse + `updateTextureMappings` / `updateBufferMappings` on the queue |
| PSO creation / pipeline library | `MTL4Compiler` (explicit, async `MTL4CompilerTask`), `MTL4Archive`, `MTL4PipelineDataSetSerializer` for harvesting/caching |
| Timestamp queries | `MTL4CounterHeap`, `writeTimestampIntoHeap` |
| Present | `MTL4CommandQueue waitForDrawable / signalDrawable` + drawable present |

Answer:
- Does Metal Shader Converter's output (top-level argument buffer convention, `metal_irconverter_runtime.h`) work as-is with `MTL4ArgumentTable`? Bind the top-level AB as a buffer in the table. Does a newer MSC version have Metal 4-specific helpers?
- Barrier granularity and cost: queue-stage barriers vs fences vs intra-encoder barriers (benchmark B3).
- Suspend/resume render passes: constraints (same descriptor? same command-buffer array commit?) and cost.
- `MTL4Compiler` threading, and `MTL4Archive` / pipeline data sets for an on-disk cache shared between runs.
- What still needs Metal 3 objects (e.g. `MTLHeap`, `MTLSharedEvent`, `CAMetalLayer` drawables) and how they interoperate with MTL4 queues.
- Availability from a Wine unix-side library: a plain arm64 dylib calling Metal, as DXMT does.

### 2.1 Projects to study (clone them into `~/Developer/_ref/`, read-only)
1. **DXMT** (github.com/3Shain/dxmt): D3D11 → Metal inside Wine. **Primary base candidate.**
   - Learn:
     - the PE/unix split and the `winemetal` bridge (how PE DLLs call Metal/ObjC from Wine; unixlib / syscall thunks);
     - swapchain via CAMetalLayer on the Wine macdrv window;
     - command-buffer and encoder lifecycle; the staging and upload ring;
     - its DXBC→AIR compiler (`airconv`, LLVM-based);
     - the build (meson + mingw + native clang);
     - how it is installed into CrossOver/Wine bottles.
   - Decide: fork DXMT and add a D3D12 front end, or start fresh and copy its Wine bridge. **Check the license.**
2. **vkd3d-proton** (github.com/HansKristian-Work/vkd3d-proton): the most complete open D3D12 implementation (on Vulkan).
   - Use it as the *semantic reference* for:
     - descriptor heaps, root signatures, and resource states and barriers (incl. enhanced barriers);
     - placed resources and aliasing, queries, fences, swapchain/DXGI behaviour, and the many app quirks it handles.
   - **Its test suite (`tests/d3d12*.c`) is a huge portable D3D12 conformance suite.** Plan to run it against our layer. Check the license (LGPL): reuse tests, don't copy core code without care.
3. **Wine vkd3d / vkd3d-shader** (gitlab.winehq.org/wine/vkd3d): a second D3D12 reference, plus HLSL/DXBC tooling.
4. **MoltenVK** (Vulkan → Metal): learn how it manages Metal encoders, argument buffers, MTLHeap aliasing, events and fences, and its known pitfalls on Apple GPUs. This is how *not* to stack layers, but it holds good Metal knowledge.
5. **KosmicKrisp / Mesa on Metal** (LunarG's Vulkan-on-Metal Mesa driver, 2025; verify its status): modern Mesa approach to Metal command emission.
6. **Apple Metal Shader Converter** (developer.apple.com/metal/shader-converter): DXIL → Metal IR.
   - Read the whole doc plus `metal_irconverter_runtime.h`:
     - the root signature → top-level argument buffer layout and the `IRDescriptorTableEntry` format;
     - the compatibility flags (D3DMetal uses `ForceTextureArray`, flag 0x100);
     - geometry-shader and tessellation emulation;
     - stage-in / vertex fetch, dual-source blend, sample-rate shading.
   - Check redistribution terms.
   - On this Mac, D3DMetal's own copy is `libmetalirconverter.dylib` inside CrossOver's `D3DMetal.framework`. Our `HZD-silicon/tools/irconv/irconv.c` already drives it (x86_64, under Rosetta). Use the public arm64 MSC for our layer.
7. **Microsoft DirectXShaderCompiler** (DXC): `dxilconv` (DXBC → DXIL converter) as an alternative to airconv for SM5 bytecode; DXIL validator; `dxil-spirv` for reference.
8. **Apple GPU (AGX) architecture notes**: Apple's TBDR docs (tile memory, load/store actions, HSR and why `discard` defeats it, memoryless targets, programmable blending, tile shaders, imageblocks), WWDC sessions on encoder and render-pass cost, and Asahi Linux's AGX documentation (tiler, render pass setup and flush). Goal: a **cost model for a render encoder**: fixed cost, per-attachment cost, per-area cost. Validate it with microbenchmarks (2.3).
9. **Wine / CrossOver integration**: how a custom `d3d12.dll` / `dxgi.dll` is loaded in a CrossOver bottle.
    - Per-exe DllOverrides in the registry; CrossOver ignores the env `WINEDLLOVERRIDES`.
    - How DXMT does it.
    - How the window, `HWND`, and the Metal layer connect (winemac.drv's `macdrv_view` / `CAMetalLayer`).
    - Display refresh and VRR (ProMotion).
10. **D3DMetal behaviour as a black box** (allowed: observing it at the Metal API boundary, as our hzprof shim does): its encoder split rules, its fence chain, its argument-buffer layout. **Do not disassemble or copy D3DMetal code.** Respect the GPTK license.
11. Optional prior art: wgpu's Metal backend (encoder management in Rust), Ryujinx's Metal backend, Dolphin's Metal backend (pipeline caching and ubershaders, for stutter ideas).

### 2.2 Questions Phase 0 must answer (write them up in `research/decisions.md`)
- Q1. Base: fork DXMT, or start fresh and borrow its Wine bridge? Criteria: license, code quality, how much of its Metal layer fits D3D12 semantics.
- Q2. ~~API level~~: **decided, Metal 4 only.** Instead, answer: which Metal 4 features does the first milestone need, and which can wait (sparse, ML encoders, mesh)?
- Q3. Binding model:
  - MSC's top-level-argument-buffer convention, or our own layout?
  - MSC can emit the layout from a root signature. A "per-pipeline compacted" layout needs either MSC options or an AIR post-pass.
  - Measure the prologue cost of each (2.3).
- Q4. DXBC path: airconv (DXMT) or dxilconv → MSC?
- Q5. Shader cache format and key: DXIL hash + layout + flags. Can MSC output be produced at install time?
- Q0. **Licensing gate, answer first (blocks Q1/Q3/Q4):**
  - Metal Shader Converter: may its library (`libmetalirconverter.dylib`) be redistributed with an open-source layer, or must users install it themselves? The whole default shader path depends on this.
  - DXMT: what is its license, and is it compatible with forking or with borrowing its Wine bridge into this project?
  - vkd3d-proton: LGPL-2.1. Reusing its tests is fine; any copied core code carries LGPL obligations.
  - Record the answers with links in `research/licenses.md`.
- Q6. How to load inside CrossOver without modifying the signed `CrossOver.app`. Use a separate bottle, or a cloned app as HZD-silicon does with `~/Applications/CrossOver-HZD.app`. **Replacing files inside `/Applications/CrossOver.app` needs the user's explicit OK.**

### 2.3 Microbenchmarks (native macOS command-line Metal app, `bench/`; no Wine needed)
- B1. Render-encoder fixed cost vs (width × height, attachment count and formats, load/store actions, depth/stencil, memoryless), with zero draws and with one tiny draw. Goal: explain the measured 0.5–1.4 ms "empty" encoders.
- B2. Cost of N consecutive encoders on the same targets vs one encoder with N× the draws.
- **B1/B2 must each run twice: with no inter-encoder sync, and with a D3DMetal-style linear fence chain (every encoder waits on the previous one before vertex/fragment).** The difference separates true per-encoder setup cost from fence-chain stall (see the caveat in section 0). If the chain explains most of it, the planner's sync work (P5) matters more than merging (P6); re-order the priorities accordingly.
- B3. Metal 4 barrier costs: `barrierAfterQueueStages` vs `MTLFence` update/wait vs `barrierAfterEncoderStages` inside a render encoder. Vertex→vertex barrier inside one render encoder (`MTLStageVertex`→`MTLStageVertex`): honoured, and at what cost? This decides whether passes with a VS-written buffer can merge.
- B4. Binding cost: MSC top-level AB + descriptor table (bound through an `MTL4ArgumentTable`) vs handles placed directly in the argument table, for N = 4/16/64 handles per draw and ~3k draws per frame. Measure CPU and GPU.
- B5. Residency: `MTLResidencySet` with 10k resources and 70 heaps; cost of updating it on resource create/destroy (streaming games create thousands per minute).
- B6. Pipeline creation: MSC conversion time; `MTL4Compiler` library and pipeline creation time, sync vs async tasks; `MTL4Archive` warm-start time.
- B7. Suspend/resume render passes across N command buffers vs one encoder vs N separate encoders (the G-buffer case).
Deliverable: `research/cost_model.md` with formulas fitted to the data. The frame planner (4.4) uses this cost model.

---

## 3. Architecture (target design; refine after Phase 0)

```
 Windows game (PE)                                            macOS (unix side)
 ┌──────────────────────────────┐   thin thunk calls   ┌──────────────────────────────────────┐
 │ d3d12.dll / dxgi.dll (PE)    │ ───────────────────▶ │ libd3d12metal (arm64 native)         │
 │  - COM objects, validation   │   (DXMT-style        │  - Metal device, queues, heaps       │
 │  - command-list RECORDING    │    winemetal bridge; │  - frame planner + encoder emitter   │
 │    into a compact IR         │    batch per submit, │  - shader pipeline (MSC/airconv),    │
 │  - descriptor heaps (shared  │    not per call)     │    caches, async compile             │
 │    memory, no thunk)         │                      │  - swapchain (CAMetalLayer)          │
 └──────────────────────────────┘                      └──────────────────────────────────────┘
```

**Correction (Phase 0, `research/decisions.md`): CrossOver 26.3's Wine is x86_64-only, so the "unix side" is an x86_64 dylib running under Rosetta, not native arm64. The Metal framework still runs natively. All of the layer's CPU code runs translated, as D3DMetal's does.**
**Update: Wine 11.23 (Nov 2026) has a native ARM64 macOS build with FEX/ARM64EC emulation. There, the unix side is native arm64 and the PE DLLs can be ARM64EC. Target both builds; ARM64 Wine is primary.**

Keep thunk crossings coarse. Recording happens PE-side into shared memory. One crossing per `ExecuteCommandLists` / `Present` / object creation, never per draw.

### 3.1 Front end (D3D12 / DXGI semantics)
- Device, CheckFeatureSupport: report the honest feature level 12_0/12_1 and resource binding tier 3 if possible. Copy the reporting choices from vkd3d-proton.
- Resources:
  - committed resources → `MTLBuffer`/`MTLTexture`;
  - placed resources → `MTLHeap` with explicit offsets (`MTLHeapTypePlacement`);
  - aliasing is legal by construction; track it for hazards (3.4).
- Views: an RTV/DSV/SRV/UAV/CBV/sampler descriptor is a small CPU struct plus a GPU-visible entry.
- Descriptor heaps:
  - shader-visible heaps = one big `MTLBuffer` of GPU descriptor entries (MSC `IRDescriptorTableEntry`, or our own format if Q3 says so);
  - `CopyDescriptors` = memcpy;
  - texture views need `MTLTexture` handles (`gpuResourceID`) and residency (3.6).
- Root signatures → binding layout (3.3). PSOs → pipeline objects (3.5).
- Queues and fences:
  - `ID3D12Fence` = `MTLSharedEvent`; queue `Wait`/`Signal` = `MTL4CommandQueue waitForEvent/signalEvent`;
  - CPU waits = `notifyListener` or polling;
  - copy and compute queues map to their own `MTL4CommandQueue`, or to the same one where that is better.
- Command allocators = `MTL4CommandAllocator`; reset when the game resets the D3D12 allocator (after its fence).
- Queries: timestamps (`MTL4CounterHeap`), occlusion (visibility result buffer), pipeline statistics (stub).
- DXGI:
  - factory, adapter (report VRAM sensibly);
  - swapchain flip model on CAMetalLayer: `maximumDrawableCount`, `displaySyncEnabled` = vsync on/off;
  - support "VRR + frame cap" and low-latency presentation (the user's priority: low input latency, no stutter).

### 3.2 Command-list recording (PE side)
- Record into a compact linear IR: state changes, draws, dispatches, copies, clears, barriers, resolves, queries.
- No Metal calls at record time. This is what makes planning possible.
- Store resolved descriptor-table GPU offsets, not pointers to live state.
- Cost target: under ~50 ns per recorded command. **Note:** this PE-side code runs as x86-64 under Rosetta, so measure it in P1 (a recording microbenchmark under Wine), not in P6. If it misses the target, move more recording logic to the native side or simplify the IR before building on it.

### 3.3 Binding model
- Default: MSC's root-signature → top-level argument buffer convention. It is correct, and it is what DXIL converted by MSC expects.
- Then the optimisation (Phase 7), per pipeline:
  - analyse which root parameters and table ranges the shader actually uses (MSC reflection);
  - and/or rewrite the AIR prologue so hot shaders read handles from fixed offsets;
  - avoid `ForceTextureArray` where the declared resource is 2D.
- Root constants and root descriptors: inline in the top-level AB, ring-allocated per draw.
- Per draw, bind through an `MTL4ArgumentTable` per stage. Update only what changed.

### 3.4 Hazard tracking
- Track per resource and subresource: the last writer (pass and stage) and readers since.
- D3D12 barriers are *hints and validation*. Correctness comes from tracked access, which is how we drop D3DMetal's conservative fence chain.
- Aliasing barriers and DiscardResource: mark contents undefined → `DontCare` loads.
- UAV barriers: a dependency only if a later access overlaps (buffer ranges, subresources).
- Emit the minimal Metal sync:
  - stage-scoped waits (`waitForFence:beforeStages:` with the *correct* stage: vertex only if a vertex-stage consumer reads the producer's output);
  - Metal 4 barriers: `barrierAfterQueueStages:beforeStages:` between encoders, `barrierAfterEncoderStages:` inside an encoder, with `MTL4VisibilityOptionResourceAlias` for aliasing;
  - `MTLFence` for single producer→consumer pairs far apart in the stream.
- Resources are untracked in Metal 4, so there is no implicit sync to fight.

### 3.5 Shader and pipeline system
- DXIL → MSC → metallib. DXBC → (airconv | dxilconv→MSC).
- **One library per unique shader + layout + flags, never per PSO.** Pipelines link libraries.
- Disk cache, keyed by hash; versioned with the layer + MSC version.
- Compile through `MTL4Compiler` with async compiler tasks on a thread pool. Persist GPU binaries with `MTL4Archive` / `MTL4PipelineDataSetSerializer`.
- Optional "shader packs": user-supplied replacement metallibs or AIR passes per shader hash (our fp16 / rematerialization work plugs in here). Off by default.
- Pre-warm: on PSO creation, which D3D12 games already do at load, compile synchronously only if the game calls `CreatePipelineState` on its render thread *and* will use the PSO immediately. Otherwise compile async, and block only at first use.

### 3.6 Residency
- `MTLResidencySet` per heap group and for committed resources, attached to the queue (`addResidencySet`). Update it on create and destroy, never per draw.
- Batch the updates (`commit` the set once per submission).

### 3.7 THE FRAME PLANNER (the core differentiator)
At `ExecuteCommandLists`, for the batch of lists (and across consecutive ECLs on the same queue, if no CPU-visible sync point intervenes):
1. **Segment** the IR into *passes*: maximal runs of draws with the same render targets and depth. Also compute and copy runs.
2. **Build the dependency graph** from tracked resource accesses (3.4). Edges carry stage info (VS-read vs PS-read vs CS, etc.).
3. **Merge**: adjacent passes with identical (or subset-compatible) attachments and no hazard that forces a flush between them become one render encoder.
   - Where the passes come from different D3D12 command lists recorded in parallel, use one `MTL4RenderPassDescriptor` with `MTL4RenderEncoderOptionSuspending/Resuming` across the corresponding `MTL4CommandBuffer`s, committed together. Parallel recording is kept and the tile pass happens once.
   - Viewport, scissor, stencil ref, depth state, cull mode and PSO are per-draw in Metal, so they never block a merge.
   - A VS→VS hazard inside a merged encoder needs `barrierAfterEncoderStages:MTLStageVertex beforeEncoderStages:MTLStageVertex` (B3 decides whether that's honoured and cheap), or prevents the merge.
4. **Reorder (conservative)**: commute independent passes to bring same-target passes together. Example: shadow maps drawn as interleaved per-material passes across 3 maps → one encoder per map.
   - Only when the graph proves independence.
   - Keep the original order for anything with CPU-visible effects: queries, predication, readbacks.
   - Gate it behind a config flag until validated.
5. **Load/store inference**:
   - Load = DontCare if the contents are undefined (discard/alias/full clear) or fully overwritten.
   - Clear folds into the load action.
   - Store = DontCare if no later reader before the next full overwrite or discard, within the planning window. Across frames, be conservative unless the resource is proven transient.
   - Memoryless for transients whose whole lifetime is inside one encoder.
6. **Emit**:
   - minimal sync (3.4);
   - coalesce copies, fills and dispatches into one unified `MTL4ComputeCommandEncoder` per segment, with intra-encoder barriers only where a real dependency exists;
   - fold clears into load actions;
   - turn `ClearUnorderedAccessView` into a compute or blit fill.
7. Use the **cost model** (2.3) to decide when merging or reordering pays off. It always pays for empty-ish encoders on large targets.

Planner invariants (tested): the output must be equivalent to executing the IR in order under D3D12 rules. Build a *reference interpreter* mode that disables all planning (1 pass = 1 encoder, full barriers) for A/B and bisecting.

### 3.8 Presentation and pacing
- Present: `waitForDrawable` / `signalDrawable` on the `MTL4CommandQueue`, then present the drawable (with `presentAtTime` where pacing needs it).
- Frame-latency waitable objects (`DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT`) map to drawable availability. Implement properly: games use it for low latency.
- Optional built-in frame cap with VRR (ProMotion 120 Hz).

### 3.9 Diagnostics (build these early; they pay for themselves)
- Env/config switches:
  - planner off / merge off / reorder off / sync-conservative;
  - per-encoder labels (pass id, targets);
  - frame dump (IR + planner decisions as JSON);
  - "null shaders" mode (all stages return), to measure structural cost;
  - per-shader replacement;
  - capture trigger for Xcode GPU capture.
- Built-in stats: encoders, barriers, waits, draws, compile stalls per frame, written to a log every N seconds.

---

## 4. Implementation phases and milestones (each needs an exit test; record results in `MILESTONES.md`)

| Phase | Content | Exit test | Rough effort |
|---|---|---|---|
| P0 Research | Section 2 (all of 2.1–2.3) | `research/licenses.md` answers Q0; `research/decisions.md` answers Q1–Q6; `cost_model.md` fitted from B1–B7, with setup cost and fence-chain stall separated | 1–2 weeks |
| P1 Skeleton | Repo, build (meson/cmake + mingw + clang), PE stubs that load in a test bottle, unix bridge, logging, Metal 4 device/queue/allocator/residency-set bring-up, recording microbenchmark under Rosetta | A trivial D3D12 test app (clear + present) shows a colour in a CrossOver bottle; per-command recording cost measured | 1 week |
| P2 Core D3D12 | Resources, heaps, descriptors, root sigs, PSOs via MSC, command lists (straight 1 pass = 1 encoder), fences, swapchain | Microsoft DirectX-Graphics-Samples (HelloTriangle → ModelViewer / MiniEngine) render correctly | 6–10 weeks |
| P3 Conformance | Run the vkd3d-proton `tests/d3d12*.c` suite through the layer (Windows build of the tests under Wine) | ≥80% pass on the features in scope, with failures triaged in `CONFORMANCE.md` | 4–6 weeks, ongoing |
| P4 First real game | HZD in a dedicated bottle (the user's games: HZD, Hellblade/UE4, Satisfactory/UE5). Straight mode, no planner. | Menu + gameplay render correctly; image diff vs D3DMetal screenshots; no hang in 30 min | 6–12 weeks |
| P5 Sync | Hazard tracker + minimal sync | Same images; GPU time vs D3DMetal measured (Metal HUD + System Trace); expect ≥ the −1.6 ms the HZD shim got | 2 weeks |
| P6 Frame planner | Merge, load/store inference, clear folding, copy batching; then reordering behind a flag | Encoder count and GPU ms vs D3DMetal on HZD/Hellblade; all-null structural cost reduced; images identical | 3–5 weeks |
| P7 Binding/shader perf | Compact layouts / no ForceTextureArray where legal; library dedupe; async compile + binary archives; optional shader packs | Per-shader GPU time down on hot shaders; zero compile hitches after warm-up | 2–4 weeks |
| P8 Breadth | More games, robustness: device removal, resize, alt-tab, HDR off, multiple swapchains | Compatibility list | open-ended |

Total to "faster than D3DMetal on one real game": ~7–10 months of focused work. Phases P2–P4 carry most of the risk; their estimates were doubled after review (2026-12-03) because the D3D12 correctness long tail (aliasing, streaming, sync edge cases) took vkd3d-proton years. Revisit after P2.

---

## 5. Test and measurement methodology (game-agnostic)

- **Deterministic frames**: PIX captures exported as C++ replays exist for HZD on the Windows PC (`~/Developer/HZD-pcshaders`; canyonfsr / canyonnat / night / oasis / menu / settle1). Build them for Windows, run them under Wine on the Mac through our layer, and compare readbacks with the PC's reference images. This gives frame-exact regression tests without playing the game.
- **Image comparison**: PSNR + LDR-FLIP. The worker has a numpy FLIP (`pc-shaders/tools/flip_ldr.py`). Thresholds are per format.
- **Performance**:
  - Metal HUD GPU ms (OCR'd by the HZD-silicon scripts) for quick A/Bs;
  - Instruments Metal System Trace for per-encoder breakdowns (`xctrace` export + `HZD-silicon/gpucap/gpiunion.py`, `gpiframe.py`);
  - frame-time series with 1% lows and max frame time (`Hellblade-silicon/tools/presents.py`).
  - Always A/B against D3DMetal on the same scene, same settings, interleaved runs.
- **Structural-cost probe**: the "null shaders" mode (3.9) on both layers. Our layer's all-null frame time must be far below D3DMetal's 17.4 ms on HZD, with per-pass cost close to the native B1 figure (~0.03 ms on the M2 Pro).
- **Reference-interpreter A/B** (3.7) to bisect planner bugs.

---

## 6. Risks and mitigations

| Risk | Mitigation |
|---|---|
| Correctness tail (aliasing, streaming, sync hangs) | Reference-interpreter mode; conservative-sync switch; frame dumps; conformance suite; deterministic replays |
| Planner bugs (reorder/merge) | Invariant tests on dumped IR; flags per optimisation; start with merge-only, reorder later |
| MSC contract or licensing | Q0 in P0 settles it before any code depends on MSC; keep the shader backend behind an interface (MSC / airconv / own) |
| Headline gain smaller than hoped (17.4 ms partly geometry and fence stall, not encoder cost) | B1/B2 with and without a fence chain in P0; re-set the −25% goal from the fitted cost model |
| Wine integration under CrossOver | Copy DXMT's proven approach; use a dedicated test bottle; never modify other bottles; ask the user before touching `/Applications/CrossOver.app` |
| CPU overhead (2.8k+ draws/frame, recording + planning) | Compact IR, no per-call thunks, profile from P2 on, keep the planner O(n) per submission |
| Metal 4 immaturity (new API, driver bugs, fewer samples) | Small reproducible tests in `bench/` for every Metal 4 feature used; Feedback Assistant reports to Apple with repro; keep features behind switches. Metal 4 needs macOS 26+ and M1+: an accepted limitation, since the target is this user's machine. |
| Legal: D3DMetal is Apple's proprietary code | Observe behaviour only at the public Metal API boundary; no disassembly, no copying |
| Scope creep | Non-goals list; features only when a target game needs them |

---

## 7. Practical context

Machine-specific and personal working rules are kept out of the public repo (local `PRIVATE-NOTES.md`, git-ignored).

---

## 8. First concrete steps (week 1)
1. Create `CLAUDE.md` (goal, rules from section 7) and `NOTES.md` in this repo. Commit.
2. Metal 4 first (2.0): read the `MTL4*.h` headers and the WWDC25 sessions, and complete `research/metal4.md`. Then clone the references (2.1) into `~/Developer/_ref/` and write `research/dxmt.md` (architecture map, license, which parts survive a move to Metal 4).
3. Settle the licensing gate (Q0) and write `research/licenses.md`.
4. Write the microbenchmark harness `bench/` (ObjC or Swift command-line tool on Metal 4, no Wine) and run B1, B2 (each with and without a fence chain), B3 and B7 first. They test the main hypothesis (per-encoder fixed cost vs sync stall) and size the planner's payoff.
5. Ask the Windows worker for:
   (a) the D3D12 feature census of the user's other D3D12 games (Hellblade UE4, Satisfactory UE5), in the same format as `xlayer/README.md` section 2;
   (b) Windows builds of the vkd3d-proton test suite and of 2–3 DirectX-Graphics-Samples;
   (c) a portable C++ prototype of the frame planner (segment, dependency graph, merge, load/store inference) that runs on HZD's captured command streams and reports the encoder count it would emit vs D3DMetal's (~216/frame).
6. Write `research/decisions.md` (Q1–Q6) and a refined phase plan. Then start P1.
