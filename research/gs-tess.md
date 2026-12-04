<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Geometry and tessellation shaders (GS/HS/DS) through MSC's emulation

Status (2026-12-04): GS and HS/DS draws implemented on branch `gs-tess` (state and open items in NOTES.md). vkd3d-proton has 26 tests behind the GS/HS/DS stub, plus most
of the 17 stream-output ones.

## What MSC 4.0b3 offers
Metal has no geometry or tessellation-evaluation stages that match D3D. MSC compiles them to **mesh pipelines**:
- `IRCompilerEnableGeometryAndTessellationEmulation(compiler, true)`, plus `IRCompilerSetInputTopology(...)` for
  the GS input primitive, before compiling **every stage of that pipeline** (VS, HS, DS, GS, PS).
- The VS compiles to an **object function** named `<entry>.dxil_irconverter_object_shader` (function constant
  `tessellationEnabled`). The GS compiles to a **mesh function** (function constant `vertex_shader_output_size_fc` =
  the VS output size). The PS stays a fragment function.
- Vertex fetch is a separate **stage-in function**, synthesized with `IRMetalLibSynthesizeStageInFunction(compiler,
  vsReflection, inputLayout, &binary)` and linked into the object stage (`objectLinkedFunctions`).
- Reflection gives the sizes and limits the draw needs: `IRShaderReflectionCopyGeometryInfo` (GS: input primitive,
  max vertices out, instance count), `...HullInfo` / `...DomainInfo` (tessellator domain, partitioning, output
  primitive, control points, max tess factor), and the VS output size.
- For HS/DS without a GS, the runtime uses a pass-through GS (`kIRTrianglePassthroughGeometryShader` etc.), which
  MSC can synthesize.

## Draw side (port of `metal_irconverter_runtime.h`, MTL4 variants)
`IRRuntime4DrawPrimitivesGeometryEmulation` / `...IndexedPrimitivesGeometryEmulation` /
`IRRuntime4Draw(Indexed)PatchesTessellationEmulation` do the following:
1. `IRRuntimeCalculateDrawInfoForGSEmulation`: fill `IRRuntimeDrawInfo` (primitive topology, vertex strides per
   object threadgroup, max input primitives per mesh threadgroup, GS instance count, index type, index buffer GPU address).
2. Compute object threadgroup count and sizes (`...ObjectTgCountForTessellationAndGeometryEmulation`,
   `...ThreadgroupSizeForGeometry`).
3. Write `IRRuntimeDrawParams` (draw args) + draw info into a scratch buffer, and bind it at
   `kIRArgumentBufferDrawArgumentsBindPoint` / `kIRArgumentBufferUniformsBindPoint`. Tessellation also needs scratch
   memory for hull outputs (`kIRArgumentBufferHullDomainBindPoint`).
4. `drawMeshThreadgroups(objectTgCount, objectTgSize, meshTgSize)` on the MTL4 render encoder.
These are a few hundred lines of arithmetic, which we reimplement in Rust (`src/unix/src/gsemu.rs`), not link.

**Licence: decided 2026-12-04 (Matteo).** `metal_irconverter_runtime.h` is **Apache-2.0** (Apple, 2023-2025), not under
the MSC EULA, and Apache-2.0 code is compatible with LGPLv3, not v2.1. The project moved to **LGPL-3.0-or-later**, so
`gsemu.rs` can be a port of that header: it keeps an `Apache-2.0` SPDX header and Apple's copyright notice (and the
Apache-2.0 text ships in `LICENSES/` or next to it), and the combined work is LGPL-3.0-or-later.

## Plan
1. `pipeline.rs`: when a PSO has GS/HS/DS:
   - compile every stage with emulation on and the input topology from `PrimitiveTopologyType` (and GS reflection);
   - synthesize the stage-in function from the VS reflection and input layout;
   - build an `MTLMeshRenderPipelineDescriptor` (object = VS object function + linked stage-in, mesh = GS or
     pass-through GS, fragment = PS, plus the same colour/depth state as today);
   - keep the `IRRuntimeGeometryPipelineConfig` / `...TessellationPipelineConfig` on the pipeline.
2. `queue.rs`: draws with an emulated pipeline go through `gsemu::draw*`, using scratch from the upload ring. Vertex
   buffers are passed as `IRRuntimeVertexBuffers` (address, length, stride) in the argument table, not as Metal
   vertex buffers.
3. Tests: a GS that expands points to quads, and an HS/DS pair that tessellates one triangle patch (count covered pixels).
4. Stream output (SO) is separate. MSC 4.0b3's public API has none, but its dylib exports
   `IRCompilerSetStreamOutEnabled` (C, not in the header) and C++-only
   `IRCreateStreamOutFunction(const IRCompiler*, IRMetalLibBinary*, const IRShaderReflection*, const D3DMStreamOutDesc&)`,
   and the GS mesh function has a `streamOutEnabled` function constant. Using them means guessing the private
   `D3DMStreamOutDesc` layout: **a decision for the humans** (undocumented and unsupported; it may change in any beta).
   The alternative is our own SO, as Asahi's honeykrisp does it (Mesa, MIT): run the last pre-raster stage as a
   compute-style pass that appends outputs to the SO buffers, then draw from them. About 13 vkd3d tests check
   results through SO (quad/line tessellation, tesslevel, primitive IDs, the stream-output tests).
   **Decided (Matteo, 2026-12-04): B1**, our own SO through a generated pass-through GS compiled with Microsoft's
   DXC and run through the GS emulation. Not the private symbols. See NOTES.md, "Stream output".

## Risks
- Pipelines with GS currently compile VS/PS without emulation. Emulation changes the VS entry point, so a PSO has to
  know up front whether it is a mesh pipeline. It does: D3D12 PSOs list every stage.
- Indirect draws (`ExecuteIndirect`) with emulated pipelines need a GPU-side compute pass to turn D3D draw args
  into mesh threadgroup counts. Defer.
- Performance: the emulation runs VS work in object threadgroups and can cost more than native vertex processing.
  It's fine for correctness first.
