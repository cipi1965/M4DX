# D3D11 in M4DX: plan for later (option c)

Status, 2026-12-04: **not started.** M4DX ships a *stub* `d3d11.dll` (`src/d3d11`). Every device-creation entry point
fails with `DXGI_ERROR_UNSUPPORTED` and null outputs. Matteo picked this as option (b) for now, with this plan
kept for later.

## Why the stub exists
Engines probe D3D11 at startup even when they render with D3D12. UE4's D3D11 RHI module and Streamline's
D3D11 pre-init are examples. In a CrossOver bottle, that probe loads CrossOver's builtin `d3d11.dll`, which is
D3DMetal's. Its shared init (`libd3dshared.dylib`, from `dispatch_once`) then runs in a process whose DXGI is
ours, and it calls a null function pointer.
- Returnal hit this on 2026-12-04 (Gioele's Mac, M2 Pro).
- `tests/d3d11/d3d11probe.cpp` reproduces it: without our override, CrossOver's d3d11 crashes on the first
  `D3D11CreateDevice`.

Wine's own builtin d3d11 (wined3d) doesn't help either: it expects wined3d's DXGI objects behind the adapter
and the swapchain.

## What a real D3D11 needs (option c)
D3D11 is an immediate-mode API: no barriers, no command allocators, no descriptor heaps. The driver tracks
hazards and versions resources. So most of the work is a state tracker in front of what M4DX already has, not
new Metal code.

### Reuse
- **Unix side:** the command-stream wire format, the encoder (passes, `Sync`, barriers), resources, heaps,
  upload ring, swapchain present, MSC pipeline creation and its shader cache.
- **Shaders:** D3D11 uses DXBC. M4DX already converts DXBC to DXIL to Metal (dxilconv, then MSC), as the
  `triangle-dxbc` suite run shows. Input layouts map onto the existing vertex-fetch path; stream output onto
  the existing SO path.
- **DXGI:** our factory, adapter and outputs. The swapchain needs a D3D11-device path besides the D3D12-queue
  one (see Plan).

### New, on the PE side
1. **Device objects:**
   - buffers, Texture1D/2D/3D, SRV/RTV/DSV/UAV;
   - sampler / blend / depth-stencil / rasterizer state objects;
   - input layouts, shaders and class linkage (stub).
   These map almost one to one onto the existing D3D12 objects.
2. **Immediate context:**
   - Records into the same wire stream as a D3D12 command list.
   - Submits on Flush, on Present, or when the stream gets large.
   - Binding model: D3D11 slots (128 SRV, 15 CB, 16 samplers, 8 UAV per stage) become generated root
     signatures with descriptor tables in a ring of shader-visible heaps, rebuilt only for dirty stages.
3. **Automatic hazard tracking:**
   - Track per-subresource state (RT / DS / SRV / UAV / copy).
   - Emit D3D12-style transition barriers before each draw, dispatch or copy.
   - Unbind conflicting views the way the D3D11 runtime does (an SRV bound while its resource becomes an RTV
     is nulled).
4. **Resource renaming:**
   - `Map(WRITE_DISCARD)` and `WRITE_NO_OVERWRITE` on dynamic buffers come from the upload ring, with
     versions retired by the queue timeline.
   - `UpdateSubresource` goes through upload memory plus a copy.
5. **Deferred contexts:** they record to their own stream. `ExecuteCommandList` splices them in. Same model
   as D3D12 bundles and lists.
6. **Queries and predicates:**
   - occlusion, timestamp/disjoint and pipeline statistics, using the D3D12 query paths;
   - event queries via the queue timeline.
7. **Interfaces:** ID3D11Device1–5 and DeviceContext1–4, with D3D11.1 features as needed: constant buffer
   offsets, logic ops, discard.
8. **Interop (optional):** `D3D11On12CreateDevice` on top of our D3D12 device, since both are ours.

### Not reusable
- DXVK: Vulkan, excluded by our decisions.
- D3DMetal: never disassembled or reused.
- Microsoft's D3D11On12 (MIT): it implements the D3D11 *driver* DDI behind Microsoft's d3d11.dll runtime,
  which we can't ship.
- DXMT (LGPL, D3D11 to Metal): may be *borrowed from with attribution* (no contributions back). Its state
  tracker and renaming design are the closest reference.

## Plan, if and when it starts
- **c0 (done):** the stub, so D3D11 probes fail cleanly.
- **c1:** device plus immediate context for one triangle (buffers, VS/PS, RTV, Draw, Present through our
  DXGI). Test: a `tests/d3d11` triangle, like `tests/triangle`.
- **c2:** hazard tracking, dynamic-buffer renaming, UpdateSubresource, samplers, all state objects. Test:
  Microsoft's D3D11 samples, the way the D3D12 samples are run now.
- **c3:** deferred contexts, queries, UAVs/compute, SO, D3D11.1 interfaces. Target: one real D3D11 game picked
  then.
- **c4:** performance: state-object caching, descriptor-ring tuning, encode off the submit thread (the same
  lever as D3D12 #102).

## Open questions for the humans
- Which D3D11 games matter? Most current UE4/UE5 titles have a D3D12 path. D3D11-only titles are already
  served by D3DMetal and DXMT.
- Should the stub become per-game opt-in (an override list), so a D3D11-only game can still fall back to
  CrossOver's d3d11 in a bottle that doesn't load M4DX's DXGI?
