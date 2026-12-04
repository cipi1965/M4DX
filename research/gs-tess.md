<!-- SPDX-License-Identifier: LGPL-2.1-or-later -->
# Geometry and tessellation shaders (GS/HS/DS) through MSC's emulation

Status: plan (2026-12-04). Nothing implemented yet. vkd3d-proton has 26 tests behind the GS/HS/DS stub, plus most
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

**Licence (decision for Matteo):** `metal_irconverter_runtime.h` is **Apache-2.0** (Apple, 2023-2025), not under the
MSC EULA. Apache-2.0 code is compatible with LGPL**v3**, but not with LGPLv2.1-only. The proposal: `gsemu.rs` is a
port that keeps an Apache-2.0 SPDX header and Apple's copyright notice. Builds that include it are distributed under the
"or later" option (LGPLv3), and the rest of the tree stays LGPL-2.1-or-later. The alternative is a clean-room
reimplementation from the documented behaviour, without reading the code. That is harder for these exact constants
(payload 16384 bytes, 32 bytes of metadata, 1024 mesh threadgroups per object threadgroup, 256 threads).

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
4. Stream output (SO) is separate: MSC has no SO. It needs our own capture of GS/VS outputs (later).

## Risks
- Pipelines with GS currently compile VS/PS without emulation. Emulation changes the VS entry point, so a PSO has to
  know up front whether it is a mesh pipeline. It does: D3D12 PSOs list every stage.
- Indirect draws (`ExecuteIndirect`) with emulated pipelines need a GPU-side compute pass to turn D3D draw args
  into mesh threadgroup counts. Defer.
- Performance: the emulation runs VS work in object threadgroups and can cost more than native vertex processing.
  It's fine for correctness first.
