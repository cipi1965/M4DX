# Metal 4 research (PLAN.md §2.0)

Machine: **Apple M5 Max**, macOS **27.2.1** (26B131), Xcode SDK **MacOSX27.2.sdk**. Date: 2026-12-03.
Primary source: `$(xcrun --sdk macosx --show-sdk-path)/System/Library/Frameworks/Metal.framework/Headers` (all `MTL4*.h`, 5,436 lines) plus `MTLDevice.h`, `MTLCommandEncoder.h`, `MTLResidencySet.h`, `MTLEvent.h`, `MTLHeap.h`, `MTLTexture.h`, `MTLSampler.h`, `MTLResourceViewPool.h`, `MTLTextureViewPool.h`, QuartzCore `CAMetalLayer.h`, Metal `MTLDrawable.h`.
References are `File.h:line` in that SDK. **[probe]** = verified by running a small test program on this machine (scratch code, not in the repo), with and without `MTL_DEBUG_LAYER=1`. **UNVERIFIED** = not provable from headers or a probe.

Unless marked otherwise, all MTL4 API is `API_AVAILABLE(macos(26.0))`. APIs that are newer than 26.0 and relevant to us:
- macOS 26.4: `MTLDevice.supportsPlacementSparse` (`MTLDevice.h:1252`).
- macOS 27.0: `MTLTextureDescriptor.minLOD`/`MTLTexture.minLOD` (`MTLTexture.h:320,599`), useful for `ResourceMinLODClamp`; RGB8/RGB16/RGB32 pixel formats (`MTLPixelFormat.h:56–208`); MSL 4.1.

## Device facts [probe]

| Query | M5 Max value |
|---|---|
| `supportsFamily:` Metal4 / Metal3 / Apple7–10 / Apple11 | YES / YES / YES / **NO** |
| `supportsPlacementSparse` | YES |
| `argumentBuffersSupport` | Tier 2 |
| `queryTimestampFrequency` | 24,000,000 Hz |
| `sizeOfCounterHeapEntry:Timestamp` | 8 bytes |
| `maxBufferLength` | 41.7 GB |
| `recommendedMaxWorkingSetSize` | 55.7 GB |
| `maxArgumentBufferSamplerCount` | 500,000 |
| `sparseTileSizeInBytes` | 16 KB |
| `newTextureViewPoolWithDescriptor:` with 1,000,000 views | OK |
| Placement heap `newTextureWithDescriptor:offset:` | OK |
| BC textures / ROG / barycentrics / 32-bit MSAA | YES / YES / YES / YES |
| `depth24Stencil8PixelFormatSupported` | **NO** (D24S8 must become D32S8) |

---

## 1. D3D12 ↔ Metal 4 mapping (verified)

Corrections to the PLAN.md table are in **bold**.

### Queues, lists, sync

| D3D12 | Metal 4 (exact selector) | Notes |
|---|---|---|
| `ID3D12Device::CreateCommandQueue` | `-[MTLDevice newMTL4CommandQueue]` / `newMTL4CommandQueueWithDescriptor:error:` (`MTLDevice.h:1404,1416`) | **The selector is `newMTL4CommandQueue`, not `newCommandQueue`** (that one returns a Metal 3 queue). The descriptor has `label` and `feedbackQueue`, which must be a serial dispatch queue (`MTL4CommandQueue.h:75–86`). |
| `ExecuteCommandLists` | `-commit:(const id<MTL4CommandBuffer>[])cbs count:(NSUInteger)n` and `-commit:count:options:(MTL4CommitOptions*)` (`MTL4CommandQueue.h:234,257`) | Array order matters (suspend/resume). `MTL4CommitOptions addFeedbackHandler:` returns `error`, `GPUStartTime` and `GPUEndTime` per commit (`MTL4CommitFeedback.h`). This replaces Metal 3's `addCompletedHandler`. |
| `ID3D12CommandQueue::Signal/Wait` (GPU side) | `-signalEvent:(id<MTLEvent>)value:(uint64_t)`, `-waitForEvent:value:` (`MTL4CommandQueue.h:266,274`) | Queue-level only. **No encoder-level or command-buffer-level event signal or wait in MTL4**, so sync points split commits. |
| `ID3D12Fence` | `MTLSharedEvent` (`newSharedEvent`, `MTLDevice.h:1008`) | CPU side: `signaledValue` (get/set), `waitUntilSignaledValue:timeoutMS:`, `notifyListener:atValue:block:` (`MTLEvent.h:55–64`). This covers `SetEventOnCompletion` and `Fence::Signal` from the CPU. |
| `ID3D12CommandAllocator` / `Reset` | `newCommandAllocator` / `newCommandAllocatorWithDescriptor:error:` (`MTLDevice.h:1385,1397`); `-reset`, `-allocatedSize` (`MTL4CommandAllocator.h:41,50`) | `reset` requires that all command buffers from the allocator have completed. An allocator serves **one command buffer at a time**; it is free again after `endCommandBuffer` (`MTL4CommandBuffer.h:59–64,103`). This matches D3D12 (one recording list per allocator). |
| `ID3D12GraphicsCommandList` (+ `Reset`/`Close`) | `-[MTLDevice newCommandBuffer]` (`MTLDevice.h:1423`) → `beginCommandBufferWithAllocator:` / `…:options:` → `endCommandBuffer` (`MTL4CommandBuffer.h:71,95,105`) | Command buffers are reusable objects. Committing before `endCommandBuffer` is an error. `begin` drops earlier `useResidencySet:` calls. |
| Debug markers (`BeginEvent`/`SetMarker`) | `pushDebugGroup:`/`popDebugGroup` on the CB; `insertDebugSignpost:` on encoders (`MTL4CommandEncoder.h:156–164`) | |
| (none) Shader printf | `MTL4CommandBufferOptions.logState` (`MTL4CommandBuffer.h:40`) | Diagnostics. |

### Passes and encoders

| D3D12 | Metal 4 | Notes |
|---|---|---|
| `OMSetRenderTargets` + draws (render pass) | `-renderCommandEncoderWithDescriptor:(MTL4RenderPassDescriptor*)` / `…options:(MTL4RenderEncoderOptions)` (`MTL4CommandBuffer.h:112,126`) | `MTL4RenderPassDescriptor` reuses the Metal 3 `MTLRenderPass*AttachmentDescriptor` types (`MTL4RenderPass.h:33–39`). It adds `renderTargetWidth/Height`, `visibilityResultBuffer`, `visibilityResultType` and `supportColorAttachmentMapping`. **It has no counter sample-buffer attachments**: use counter heaps instead. |
| `BeginRenderPass` with `SUSPENDING`/`RESUMING` flags (the closest D3D12 analogue) | `MTL4RenderEncoderOptionSuspending = 1<<0`, `MTL4RenderEncoderOptionResuming = 1<<1` (`MTL4RenderCommandEncoder.h:38–54`) | See §2.3. Validated [probe]. |
| Dispatch | `MTL4ComputeCommandEncoder`: `dispatchThreads:threadsPerThreadgroup:`, `dispatchThreadgroups:threadsPerThreadgroup:` (`MTL4ComputeCommandEncoder.h:77,87`) | `setComputePipelineState:`, `setThreadgroupMemoryLength:atIndex:`. |
| `CopyBufferRegion` | `copyFromBuffer:sourceOffset:toBuffer:destinationOffset:size:` (`:355`) | On the **compute** encoder; there is no MTL4 blit encoder. Stage = `MTLStageBlit`. |
| `CopyTextureRegion` (tex→tex) | `copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:` (`:242`); whole-resource `copyFromTexture:toTexture:` (`:172`); slices/levels variant (`:202`) | `CopyResource` = `copyFromTexture:toTexture:` or a buffer copy. |
| `CopyTextureRegion` (buf↔tex, placed footprints) | `copyFromBuffer:sourceOffset:sourceBytesPerRow:sourceBytesPerImage:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:[options:]` (`:393,442`); `copyFromTexture:…toBuffer:destinationOffset:destinationBytesPerRow:destinationBytesPerImage:[options:]` (`:285,336`) | `options` = `MTLBlitOption` (depth/stencil plane select). |
| `ClearUnorderedAccessView{Uint,Float}` | `fillBuffer:range:value:(uint8_t)` (`:552`) **only for a byte-repeating pattern** | **No texture fill and no 32-bit or 4-component fill in MTL4.** General UAV clears need our own compute kernel. |
| `ClearRenderTargetView` / `ClearDepthStencilView` | Load action `MTLLoadActionClear` + `clearColor`/`clearDepth`/`clearStencil` on the attachment | A clear of part of a target (rects), or one inside a pass, needs a fullscreen draw. |
| `ResolveSubresource` | `MTLStoreActionMultisampleResolve` / `StoreAndMultisampleResolve` + `resolveTexture/Level/Slice` (`MTLRenderPass.h:38–45,97–113`); depth: `MTLMultisampleDepthResolveFilter` Sample0/Min/Max | **The compute encoder has no resolve command.** A standalone resolve = a render pass with load Load + store Resolve, or a compute kernel (formats, `ResolveSubresourceRegion`, modes). |
| `DiscardResource` | load/store `DontCare`; `setColorStoreAction:atIndex:`, `setDepthStoreAction:`, `setStencilStoreAction:` can be set late, inside the encoder (`MTL4RenderCommandEncoder.h:237–250`) | Good for store inference: the planner can decide the store action at the end of the pass. |
| Mip generation (not D3D12, used by the layer) | `generateMipmapsForTexture:` (`:543`) | |
| `ExecuteIndirect` (draw / drawIndexed / dispatch signatures) | `drawPrimitives:indirectBuffer:(MTLGPUAddress)`, `drawIndexedPrimitives:indexType:indexBuffer:indexBufferLength:indirectBuffer:` (`MTL4RenderCommandEncoder.h:446,484`); `dispatchThreadgroupsWithIndirectBuffer:threadsPerThreadgroup:`, `dispatchThreadsWithIndirectBuffer:` (`MTL4ComputeCommandEncoder.h:109,118`); `drawMeshThreadgroupsWithIndirectBuffer:…` (`:587`) | Each call is a **single** indirect command: there is no multi-draw count and no count buffer. A `MaxCommandCount`/count buffer, or root-argument changes per command, need an ICB plus a GPU kernel that writes it: `executeCommandsInBuffer:withRange:` / `…indirectBuffer:` (`:504,532`; compute `:134,163`). PSOs referenced from ICBs must be in a residency set (`:494`). Indirect address alignment: 4 bytes. |
| ICB maintenance | `resetCommandsInBuffer:withRange:`, `copyIndirectCommandBuffer:…`, `optimizeIndirectCommandBuffer:withRange:` (compute `:627–651`) | The ICB descriptor gained `inheritDepthStencilState/DepthBias/DepthClipMode/CullMode/FrontFacingWinding/TriangleFillMode` in 26.0 (`MTLIndirectCommandBuffer.h:78–103`). |
| Raytracing AS build | `buildAccelerationStructure:descriptor:scratchBuffer:` and refit, copy, compact on the compute encoder (`:686–815`) | Out of scope for now. |

### Render state (all per-draw dynamic on the MTL4 render encoder)

| D3D12 | Metal 4 selector (`MTL4RenderCommandEncoder.h`) | Notes |
|---|---|---|
| `SetPipelineState` (graphics) | `setRenderPipelineState:` (`:80`) + `setDepthStencilState:` (`:195`) | D3D12 PSO = Metal render PSO + `MTLDepthStencilState` + dynamic raster state below. |
| `RSSetViewports` | `setViewport:` / `setViewports:count:` (`:88,101`) | Selected by `[[viewport_array_index]]`. Maximum count not in the headers (**UNVERIFIED**; D3D12 needs 16). |
| `RSSetScissorRects` | `setScissorRect:` / `setScissorRects:count:` (`:160,171`) | **The rect "needs to lie completely within the current render attachment"** (`:158`). Clamp D3D12 rects, and drop draws whose clamped rect is empty. |
| `OMSetStencilRef` | `setStencilReferenceValue:` / `setStencilFrontReferenceValue:backReferenceValue:` (`:202,214`) | |
| `OMSetBlendFactor` | `setBlendColorRed:green:blue:alpha:` (`:187`) | |
| Depth bias (PSO raster state) | `setDepthBias:slopeScale:clamp:` (`:138`) | Dynamic in Metal. |
| `DepthClipEnable` | `setDepthClipMode:` (`:127`) | |
| `CullMode`, `FrontCounterClockwise`, `FillMode` | `setCullMode:`, `setFrontFacingWinding:`, `setTriangleFillMode:` (`:122,628,178`) | |
| **Depth bounds** (`OMSetDepthBounds`) | **`setDepthTestMinBound:maxBound:` (`:152`)**, also on Metal 3 encoders since 26.0 (`MTLRenderCommandEncoder.h:332`) | **Contradicts the expectation that Metal lacks depth bounds.** Bounds must be in [0,1]; (0,1) disables the test. |
| `IASetPrimitiveTopology` | `MTLPrimitiveType` per draw: Point, Line, LineStrip, Triangle, TriangleStrip (`MTLRenderCommandEncoder.h:30–36`); PSO `inputPrimitiveTopology` class (`MTL4RenderPipeline.h:201`) | **No adjacency topologies, no patch lists, no fans.** |
| `IASetIndexBuffer` + `DrawIndexedInstanced` | `drawIndexedPrimitives:indexCount:indexType:indexBuffer:(MTLGPUAddress)indexBufferLength:instanceCount:baseVertex:baseInstance:` (`:418`) | **No index-buffer binding state**: the GPU address and length are passed **on every draw**. D3D12 `StartIndexLocation` = address + start×size. Out-of-bounds indices give vertex_id 0 (`:339–340`). Alignment: 2 or 4 bytes. |
| `DrawInstanced` | `drawPrimitives:vertexStart:vertexCount:instanceCount:baseInstance:` (`:312`) | |
| `IASetVertexBuffers` | **No `setVertexBuffer` in MTL4.** Use `MTL4ArgumentTable setAddress:attributeStride:atIndex:` with `supportAttributeStrides=YES` (`MTL4ArgumentTable.h:50,84`) and a PSO `vertexDescriptor` (`MTL4RenderPipeline.h:173`) | Vertex buffers share the table's **31 buffer slots** with root CBV/SRV/UAVs. Dynamic stride avoids baking the stride into the PSO. With MSC, vertex fetch normally goes through its stage-in/vertex-fetch layout (**UNVERIFIED**, check the MSC docs). |
| Occlusion queries (`BeginQuery`/`EndQuery` OCCLUSION / BINARY_OCCLUSION) | `MTL4RenderPassDescriptor.visibilityResultBuffer` + `visibilityResultType` (Reset / **Accumulate**, new in 26.0) (`MTL4RenderPass.h:97,100`; `MTLRenderPass.h:57–64`) + `setVisibilityResultMode:(Boolean|Counting)offset:` (`:228`) | Offset must be a multiple of 8. `ResolveQueryData` = buffer copy. Accumulate helps when a query spans suspend/resume or split passes. |
| Timestamp queries | `MTL4CounterHeap` (`newCounterHeapWithDescriptor:error:`, `MTLDevice.h:1519`, type `MTL4CounterHeapTypeTimestamp`). Write: `-[MTL4CommandBuffer writeTimestampIntoHeap:atIndex:]` (`MTL4CommandBuffer.h:174`); `-[MTL4ComputeCommandEncoder writeTimestampWithGranularity:intoHeap:atIndex:]` (`:832`); `-[MTL4RenderCommandEncoder writeTimestampWithGranularity:afterStage:intoHeap:atIndex:]` (`:645`) | **PLAN.md's `writeTimestampIntoHeap` exists only on the command buffer.** Encoders use `writeTimestampWithGranularity:…` (Relaxed / Precise; Precise "may cause splitting of command encoders", `MTL4Counters.h:48`, so **never use Precise inside merged passes**). Resolve: GPU `resolveCounterHeap:withRange:intoBuffer:waitFence:updateFence:` (`MTL4CommandBuffer.h:208`, runs in `MTLStageBlit`) or CPU `resolveCounterRange:` (`MTL4Counters.h:92`). Ticks → seconds via `queryTimestampFrequency` (24 MHz here). |
| Pipeline-statistics / SO-statistics queries | **None** (`MTL4CounterHeapType` = Invalid, Timestamp only: `MTL4Counters.h:24–31`) | Stub them. |
| Dual-source blend | `MTLBlendFactorSource1Color/Source1Alpha` (+OneMinus) (`MTLRenderPipeline.h:41–43`), used in `MTL4RenderPipelineColorAttachmentDescriptor` | |
| Alpha-to-coverage | `MTL4RenderPipelineDescriptor.alphaToCoverageState` (`:179`) | |
| Sample positions | `MTL4RenderPassDescriptor setSamplePositions:count:` (`MTL4RenderPass.h:108`) | Per pass, not per draw. |
| View instancing | `setVertexAmplificationCount:viewMappings:` (`:116`), **maximum 2** | D3D12 allows 4. |
| Sampler `MipLODBias`, min/max reduction | `MTLSamplerDescriptor.lodBias`, `reductionMode` (Minimum/Maximum) — **new in 26.0** (`MTLSampler.h:93–100,169,204`) | Border colour: only TransparentBlack / OpaqueBlack / OpaqueWhite (`MTLSampler.h:74–90`). |

### Binding, descriptors, PSOs

| D3D12 | Metal 4 | Notes |
|---|---|---|
| Root signature / root parameters | `MTL4ArgumentTable` (`newArgumentTableWithDescriptor:error:`, `MTLDevice.h:1435`). Bound with `-[MTL4RenderCommandEncoder setArgumentTable:atStages:(MTLRenderStages)]` (`:621`), `-[MTL4ComputeCommandEncoder setArgumentTable:]` (`:661`) | Metal **snapshots** the table at each draw or dispatch (`MTL4RenderCommandEncoder.h:615`). One table object can be mutated between draws: this is the "update only what changed" model. |
| Root CBV/SRV/UAV (GPU VA) | `setAddress:(MTLGPUAddress)atIndex:` (`MTL4ArgumentTable.h:69`) | **Buffers are bound by GPU address**, with the offset baked into the address. A D3D12 GPU VA can map 1:1 if we keep a VA→`gpuAddress` scheme. |
| Root constants | **No `setBytes` in MTL4.** Ring-allocate constants in a buffer and `setAddress:` them | Matches PLAN 3.3. |
| Descriptor table → MSC top-level AB | Bind the top-level argument buffer's GPU address with `setAddress:atIndex:` | MSC's binding convention: **UNVERIFIED** against Metal 4 (MSC is not installed here; §2.1). |
| Shader-visible descriptor heap | One `MTLBuffer` of entries holding `gpuAddress` / `gpuResourceID` | `MTLSamplerState` and `MTLDepthStencilState` also have `gpuResourceID` (`MTLDepthStencil.h:96`). |
| SRV/UAV *texture views* (CreateShaderResourceView) | **`MTLTextureViewPool`** (`newTextureViewPoolWithDescriptor:error:`, `MTLDevice.h:1450`): `setTextureView:descriptor:(MTLTextureViewDescriptor*)atIndex:` → `MTLResourceID`; `setTextureViewFromBuffer:descriptor:offset:bytesPerRow:atIndex:` (typed buffer SRV/UAV); `copyResourceViewsFromPool:sourceRange:destinationIndex:` (`MTLTextureViewPool.h:29–64`, `MTLResourceViewPool.h:56`) | **Not in the plan, and important.** Lightweight views with no `MTLTexture` object per view: pixel format, type, level range, slice range, swizzle (`MTLTexture.h:269–299`). A 1M-view pool works [probe]. `CopyDescriptors` stays a memcpy of `MTLResourceID`s once views live in a pool. |
| Sampler descriptors | `MTLSamplerState.gpuResourceID`; table `setSamplerState:atIndex:` | Need `supportArgumentBuffers=YES` on the descriptor for heap use (Metal 3 rule, **UNVERIFIED** for MTL4). |
| `CreateGraphicsPipelineState` / `CreateComputePipelineState` | `MTL4Compiler` `newRenderPipelineStateWithDescriptor:compilerTaskOptions:error:` (`MTL4Compiler.h:170`), compute `:137`, async variants `:270–325` | The result types are the **Metal 3** `MTLRenderPipelineState` / `MTLComputePipelineState` protocols. |
| PSO sharing / unknown RT formats | `MTLPixelFormatUnspecialized`, `MTL4BlendStateUnspecialized`, `MTLBlendFactor/Operation/ColorWriteMaskUnspecialized` + `newRenderPipelineStateBySpecializationWithDescriptor:pipeline:error:` (`MTL4Compiler.h:213`, async `:345`) | **Not in the plan.** Compile the VS/PS once and specialize cheaply per RT-format and blend combination. Fits "one library per shader, pipelines link libraries". |
| `ID3D12PipelineLibrary` / disk cache | `MTL4Archive` (`newArchiveWithURL:error:`, `MTLDevice.h:1478`) + `MTL4CompilerTaskOptions.lookupArchives` (`MTL4Compiler.h:75`); `MTL4PipelineDataSetSerializer` (`MTLDevice.h:1489`) | See §2.4. |
| Load MSC `.metallib` | `-[MTLDevice newLibraryWithData:(dispatch_data_t)error:]` / `newLibraryWithURL:error:` (`MTLDevice.h:773,781`) | **`MTL4LibraryDescriptor` takes only MSL `source`** (`MTL4LibraryDescriptor.h:26`). Binary libraries still come from `MTLDevice`. `MTL4LibraryFunctionDescriptor{name, library}` then feeds the MTL4 pipeline descriptors. |

### Memory, residency, presentation

| D3D12 | Metal 4 | Notes |
|---|---|---|
| Committed resource | `newBufferWithLength:options:` / `newTextureWithDescriptor:` | MTL4 does no hazard tracking. Heaps default to Untracked (`MTLHeap.h:79`). Create standalone resources with `MTLHazardTrackingModeUntracked` anyway (**UNVERIFIED** whether MTL4 ignores the mode). |
| Placed resource / heap | `MTLHeapDescriptor.type = MTLHeapTypePlacement`; `-[MTLHeap newBufferWithLength:options:offset:]`, `newTextureWithDescriptor:offset:` (`MTLHeap.h:235,249`); sizes from `heapBufferSizeAndAlignWithLength:options:` / `heapTextureSizeAndAlignWithDescriptor:` (`MTLDevice.h:664,671`) | "Any resources … at overlapping … range are implicitly aliased" (`MTLHeap.h:229`). Works [probe]. |
| Aliasing barrier | barrier with `MTL4VisibilityOptionResourceAlias` (`MTL4CommandEncoder.h:32`) | |
| Reserved (tiled) resources | Placement sparse: `newBufferWithLength:options:placementSparsePageSize:` (`MTLDevice.h:1507`), `MTLTextureDescriptor.placementSparsePageSize` (`MTLTexture.h:263`), heap `maxCompatiblePlacementSparsePageSize` (`MTLHeap.h:112`). Queue ops: `updateTextureMappings:heap:operations:count:`, `copyTextureMappingsFromTexture:toTexture:operations:count:`, `updateBufferMappings:heap:operations:count:`, `copyBufferMappingsFromBuffer:toBuffer:operations:count:` (`MTL4CommandQueue.h:368–427`) | Mapping updates need a barrier on **`MTLStageResourceState`** (`MTL4CommandQueue.h:92,359`). Sparse tiers: buffer Tier1, texture Tier1/Tier2 (`MTLResource.h:200–249`). Unbacked reads return 0; writes are dropped. |
| MakeResident / Evict | `MTLResidencySet` (`newResidencySetWithDescriptor:error:`, `MTLDevice.h:1328`): `addAllocation(s):`, `removeAllocation(s):`, `removeAllAllocations`, **`commit`**, `requestResidency`, `endResidency`, `allocationCount`, `allocatedSize`, `containsAllocation:` (`MTLResidencySet.h:70–136`) | Attach with `-[MTL4CommandQueue addResidencySet(s):]` (**max 32 sets per queue**, `MTL4CommandQueue.h:315`) or `-[MTL4CommandBuffer useResidencySet(s):]` (`MTL4CommandBuffer.h:144`). Adding a heap covers its resources. `Evict` ≈ `endResidency` on a set or removal. |
| Swapchain buffers | `CAMetalLayer nextDrawable`; `maximumDrawableCount` **range [2,3]** (`CAMetalLayer.h:105–108`); `displaySyncEnabled`; `allowsNextDrawableTimeout` | **Add `CAMetalLayer.residencySet` to the queue** (`CAMetalLayer.h:171`, macOS 26). The system keeps it current; we must not modify it. |
| Present | `-[MTL4CommandQueue waitForDrawable:]` **before** committing CBs that touch the drawable; `-signalDrawable:` **after** committing them and **before** `present`/`presentAtTime:`/`presentAfterMinimumDuration:` (`MTL4CommandQueue.h:277–308`) | `signalDrawable` is once per drawable and fails if called after `present`. `waitForDrawable` must be called once per queue that touches it. Pacing: `presentAtTime:`, `addPresentedHandler:`, `presentedTime` (`MTLDrawable.h:32–52`). |
| Device removed | `MTL4CommandQueueErrorDeviceRemoved` is **deprecated in 27.0: "cannot occur on Apple Silicon"** (`MTL4CommandQueue.h:28`) | Map Timeout / AccessRevoked / OutOfMemory to `DXGI_ERROR_DEVICE_HUNG/RESET`. |

---

## 2. Answers to PLAN.md §2.0 questions

### 2.1 Does MSC output work as-is with `MTL4ArgumentTable`?
- **Answer: very likely yes for the top-level argument buffer; MSC 4.0 has no Metal 4-specific helpers that I could verify. Treat both as UNVERIFIED.**
- What makes it plausible: the table binds a buffer by raw GPU address (`setAddress:atIndex:`, `MTL4ArgumentTable.h:69`), and MSC's convention is "top-level AB in a fixed buffer slot". Residency of everything the AB references must come from residency sets: there is no `useResource` in MTL4 (confirmed: no `useResource`, `setVertexBuffer` or `setBytes` in any `MTL4*.h`).
- What I could not check:
  - MSC is not installed on this machine.
  - Apple's MSC page lists **4.0 (beta)**, whose changelog has only "2D compute derivatives; NaN/Inf optimization on by default", and says nothing about Metal 4 or MTL4 argument tables ([shader-converter](https://developer.apple.com/metal/shader-converter)).
  - Which buffer index MSC uses for the top-level AB (index 2 in older versions, from memory, **UNVERIFIED**), and whether `metal_irconverter_runtime.h` has MTL4 helpers.
- Action: install MSC 4.0 and grep `metal_irconverter_runtime.h` for `MTL4`.

### 2.2 Barrier API family: granularity and cost
The barriers are all on `MTL4CommandEncoder` (`MTL4CommandEncoder.h`) and apply to **work on the same queue**:

| Selector | Scope | Semantics (header) |
|---|---|---|
| `- barrierAfterQueueStages:(MTLStages)afterQueueStages beforeStages:(MTLStages)beforeStages visibilityOptions:(MTL4VisibilityOptions)` (`:70`) | **consumer**, cross-encoder | Work in *this* encoder for `beforeStages` waits for `afterQueueStages` work in *prior encoders* on the queue. "Metal can reorder the exact point… encode the barrier as close to the command that consumes the resource as possible. Don't use this for synchronizing within the same pass." |
| `- barrierAfterStages:(MTLStages)afterStages beforeQueueStages:(MTLStages)beforeQueueStages visibilityOptions:` (`:91`) | **producer**, cross-encoder | Work in *subsequent encoders* for `beforeQueueStages` waits for `afterStages` work in this encoder (and prior ones). |
| `- barrierAfterEncoderStages:(MTLStages)after beforeEncoderStages:(MTLStages)before visibilityOptions:` (`:113`) | **intra-pass** | Only stages this encoder can run (compute: Dispatch/Blit/AccelerationStructure). |
| `- updateFence:(id<MTLFence>) afterEncoderStages:(MTLStages)` (`:130`) / `- waitForFence:(id<MTLFence>) beforeEncoderStages:(MTLStages)` (`:148`) | point-to-point, same queue only | "schedule update and wait operations on the same command queue" (`:138`). `MTLFence` is the Metal 3 object (`newFence`, `MTLDevice.h:871`). |
| Cross-queue | `MTLSharedEvent` via queue `signalEvent`/`waitForEvent` | No encoder-level event ops in MTL4. |

- **PLAN.md wording to fix:** there is no plain `barrierAfterEncoderStages:` or `barrierAfterStages:`. The selectors are the three above, and all take `visibilityOptions:`.
- `MTLStages` (`MTLCommandEncoder.h:42–76`):

  | Value | Bit |
  |---|---|
  | `MTLStageVertex` | 1<<0 |
  | `MTLStageFragment` | 1<<1 |
  | `MTLStageTile` | 1<<2 |
  | `MTLStageObject` | 1<<3 |
  | `MTLStageMesh` | 1<<4 |
  | `MTLStageResourceState` | 1<<26 |
  | `MTLStageDispatch` | 1<<27 |
  | `MTLStageBlit` | 1<<28 |
  | `MTLStageAccelerationStructure` | 1<<29 |
  | `MTLStageMachineLearning` | 1<<30 |
  | `MTLStageAll` | NSIntegerMax |

  There is **no separate "render target write / attachment store" stage**. Presumably RT writes count as Fragment (**UNVERIFIED**; B3 should test RT-write → sample hazards).
- `MTL4VisibilityOptions` (`MTL4CommandEncoder.h:19–34`):
  - `None` = execution-only barrier;
  - `Device` = flush to the GPU coherence point;
  - `ResourceAlias` = make aliased virtual addresses coherent.
- `-[MTL4ComputeCommandEncoder stages]` reports which stages the encoder contains (`:46`). The planner can use it to narrow masks.
- **Cost: UNVERIFIED.** This is B3. The header only warns that Metal may move queue barriers, and that Precise timestamps can split encoders.
- VS→VS inside one render encoder: the API accepts `barrierAfterEncoderStages:MTLStageVertex beforeEncoderStages:MTLStageVertex` (any stages "for which this encoder can encode commands"). Whether a TBDR GPU honours it cheaply is B3.

### 2.3 Suspend/resume render passes: constraints
From the header (`MTL4RenderCommandEncoder.h:23–37`, repeated at `MTL4CommandQueue.h:220–229`):
1. Commit all the command buffers **together in one array** to a single `commit:count:` or `commit:count:options:`.
2. The first CB contains the pass started with Suspending.
3. The last CB contains *the same render pass* started with Resuming.
4. Intermediate CBs use Resuming|Suspending.
5. The sequence must not intermix with compute, blit, AS or ML encoding.
6. A CB must not contain a Suspending pass if it already contains a Resuming pass.

Checked under `MTL_DEBUG_LAYER=1` [probe]:

| Case | Result |
|---|---|
| 3 CBs (S, R\|S, R) in one commit | OK; GPU time 0.048 ms for 3 empty segments |
| Same CBs committed in two separate `commit` calls | assert "Suspended render pass … was never resumed." **The single-commit rule is enforced.** |
| A compute encoder after the suspending encoder in the same CB | assert "Command buffers with suspending render command encoders cannot start any new command encoders." **The suspending pass must be the last encoder of its CB.** |
| Resuming descriptor with a different attachment texture | assert "… are not equal." **The descriptor must match (same attachments).** |

Consequences for the planner:
- The ECL batch must be committed as one array. A queue `signalEvent`/`waitForEvent` cannot sit between the parts.
- Load actions apply once, at the first segment, and store actions at the last (**UNVERIFIED** in detail; the late `set*StoreAction` calls should be issued in the last segment).
- Cost is B7.

### 2.4 `MTL4Compiler` threading, `MTL4Archive`, pipeline data sets
- **Creation:** `-[MTLDevice newCompilerWithDescriptor:error:]` (`MTLDevice.h:1466`). `MTL4Compiler` is `NS_SWIFT_SENDABLE` (`MTL4Compiler.h:89`), so it is safe to share across threads.
- **Sync API:** `newLibraryWithDescriptor:error:`, `newDynamicLibrary:error:`, `newComputePipelineStateWithDescriptor:[dynamicLinkingDescriptor:]compilerTaskOptions:error:`, `newRenderPipelineStateWithDescriptor:[dynamicLinkingDescriptor:]compilerTaskOptions:error:`, `newRenderPipelineStateBySpecializationWithDescriptor:pipeline:error:`, `newBinaryFunctionWithDescriptor:compilerTaskOptions:error:`.
- **Async API:** the same methods with `completionHandler:`, each returning `id<MTL4CompilerTask>` (`MTL4Compiler.h:238–381`). A task has `status` (None/Scheduled/Compiling/Finished) and `waitUntilCompleted` (`MTL4CompilerTask.h:21–48`). This is the "compile async, block at first use" primitive PLAN 3.5 wants.
- **Thread count / QoS: UNVERIFIED** (B6). There is no thread-pool control in the API: the "Metal compiler service" decides.
- **`MTL4Archive`** (`MTL4Archive.h:45`):
  - read-only; opened with `newArchiveWithURL:error:`;
  - two uses: create PSOs straight from it (`newRender/ComputePipelineStateWithDescriptor:[dynamicLinkingDescriptor:]error:`), or speed up compiles via `MTL4CompilerTaskOptions.lookupArchives` (searched in order);
  - lookup is by **pipeline descriptor**, and `MTL4PipelineDescriptor.label` "uniquely identifies a pipeline… look up … by name in a binary archive" (`MTL4PipelineState.h:98–101`);
  - archives are device-specific ("Only add … compatible with the Metal device").
- **`MTL4PipelineDataSetSerializer`** (`MTL4PipelineDataSetSerializer.h`):
  - attach it via `MTL4CompilerDescriptor.pipelineDataSetSerializer` and it captures every pipeline that compiler builds;
  - config `CaptureDescriptors` (default) → `serializeAsPipelinesScriptWithError:`, a script for offline `metal-tt`;
  - config `CaptureBinaries` → `serializeAsArchiveAndFlushToURL:error:` writes an `MTL4Archive` file;
  - its contents are opaque and do not speed up other compilers.
- **On-disk cache design:**
  - run 1: compiler + serializer (`CaptureBinaries`) → flush to `cache/<hash>.mtl4archive` at exit or periodically;
  - run N: `newArchiveWithURL` → `lookupArchives` on every task, plus our own DXIL→metallib cache for MSC output;
  - whether a flushed archive can be appended to incrementally, or each run must write a new one: **UNVERIFIED**.

### 2.5 Which Metal 3 objects are still required, and how they interoperate

| Object | Still needed? | Evidence |
|---|---|---|
| `MTLDevice`, `MTLBuffer`, `MTLTexture`, `MTLHeap`, `MTLSamplerState`, `MTLDepthStencilState`, `MTLLibrary`, `MTLFunction` | Yes: the resource and state types are shared | MTL4 APIs take these protocols directly |
| `MTLRenderPipelineState` / `MTLComputePipelineState` | Yes: they are what `MTL4Compiler` returns | `MTL4Compiler.h:137,170` |
| `MTLFence` | Yes, for MTL4 fences | `MTL4CommandEncoder.h:130,148` |
| `MTLEvent` / `MTLSharedEvent` | Yes, for queue sync | `MTL4CommandQueue.h:266,274` |
| `MTLResidencySet` | Yes (macOS 15 type) | `MTL4CommandQueue.h:318` |
| `MTLIndirectCommandBuffer` | Yes, for ExecuteIndirect beyond single draws | `MTL4RenderCommandEncoder.h:504` |
| `MTLRenderPass{Color,Depth,Stencil}AttachmentDescriptor` | Yes | `MTL4RenderPass.h:33–39` |
| `MTLVertexDescriptor`, `MTLLogicalToPhysicalColorAttachmentMap` | Yes | `MTL4RenderPipeline.h:173`; `MTL4RenderCommandEncoder.h:75` |
| `CAMetalLayer` / `CAMetalDrawable` | Yes. Interop: `waitForDrawable`/`signalDrawable` + `layer.residencySet` | §1 table |
| `MTLCommandQueue` / `MTLCommandBuffer` / Metal 3 encoders | **No** | |

Interop notes:
- An MTL4 queue waits on and signals `MTLSharedEvent`s like any other queue, so a Metal 3 queue (for example the system compositor's) can be synchronised through events. Mixing on our side is not needed.
- The MTL4 render-pipeline docs mention that `MTLRenderCommandEncoder` honours the same colour-attachment map (`MTL4RenderPipeline.h:39`): the two encoder families coexist.

### 2.6 Availability from a Wine unix-side library
- Every API here is plain Objective-C / C in `Metal.framework`. MTL4 classes are reachable from a plain arm64 dylib exactly like DXMT's calls; there is no app-bundle or entitlement requirement in the headers.
- The probes above ran as a bare command-line binary with no bundle or `Info.plist`, which **[probe]** confirms MTL4 works outside an app.
- Thread-safety: `MTL4CommandQueue` and `MTL4Compiler` are `NS_SWIFT_SENDABLE`. Command buffers and allocators are not, so keep one per recording thread.

---

## 3. Gotchas: D3D12 has it, Metal 4 lacks it or differs

| Item | Status in Metal 4 | Evidence / consequence |
|---|---|---|
| Depth bounds test | **Present** (`setDepthTestMinBound:maxBound:`) | Not a gap. `MTL4RenderCommandEncoder.h:152` |
| Geometry shaders, hull/domain (tessellation) | No GS. **The MTL4 render encoder has no tessellation**: no `drawPatches`, no tessellation-factor buffer, and no patch topology in `MTLPrimitiveType` | GS/HS/DS must be emulated with mesh/object shaders (`drawMeshThreadgroups…`, `MTL4MeshRenderPipelineDescriptor`). MSC's emulation path for this exists for Metal 3 (**UNVERIFIED** for MTL4). |
| Adjacency topologies, triangle fans, line/point lists with adjacency | Absent | `MTLRenderCommandEncoder.h:30–36` |
| Index buffer as bound state | Absent: address + length on every indexed draw | Track IA state in our IR. No 8-bit indices (UInt16/UInt32 only). |
| Primitive restart control (`IBStripCutValue`) | No API in the headers. Metal always restarts strips on 0xFFFF / 0xFFFFFFFF | **UNVERIFIED** (Metal docs, from memory). `DISABLED` with strips containing the max index is not representable. Rare. |
| Vertex buffer binding state | Absent: argument-table slots shared with other buffers (31 max) | `MTL4ArgumentTable.h:26` |
| Root constants / `setBytes` | Absent | Ring buffer + `setAddress:`. |
| Argument-table limits | **31 buffers, 128 textures, 16 samplers per table** (`MTL4ArgumentTable.h:26,31,36`) | Only enforced by the debug layer [probe]: without validation, 32/129/17 "succeed". Fine for an MSC-style top-level AB. |
| UAV / texture clear with typed values | No texture fill; `fillBuffer` is byte-only | Own compute kernels. |
| Standalone MSAA resolve command | Absent | Render-pass store-resolve or compute. |
| Partial-rect RT/DS clears | Absent: clear is load-action only | Draw a quad. |
| Scissor larger than the RT | Not allowed ("lie completely within") | Clamp. |
| Pipeline-statistics queries, SO queries, predication (`SetPredication`) | Absent | Stub or emulate predication with ICB/compute. |
| Stream output | Absent | Emulate (vertex shader writes to a buffer) or unsupported. |
| Arbitrary sampler border colour | Only 3 presets | Map to the nearest preset; static samplers already use those 3. |
| Logic ops (`LogicOpEnable`) | No API in the MTL4 colour-attachment descriptor | Not representable (rarely used). `MTL4RenderPipeline.h:46–95` |
| Conservative rasterization, line width, forced sample count | No API found in the headers | Treat as unsupported. |
| View instancing > 2 views | Max 2 (`MTL4RenderCommandEncoder.h:113`) | |
| D24S8 | Not on this GPU (`depth24Stencil8PixelFormatSupported = NO`) [probe] | Use D32S8. Copies and readbacks need conversion. |
| Device removed | Cannot happen on Apple Silicon (`MTL4CommandQueue.h:28`) | |
| Event wait/signal inside a command list | Queue-level only | A D3D12 `Wait` in the middle of an ECL batch splits the commit, which also limits suspend/resume groups. |
| Residency sets per queue | Max 32 (`MTL4CommandQueue.h:315`) | One set per heap would not scale. Use a few large sets (for example: static, streaming, transient, plus the layer's own). |
| Drawable count | `maximumDrawableCount` ∈ [2,3] | DXGI `BufferCount` > 3 must be virtualised (render to our own images, then blit or present). |

---

## 4. Milestone needs (answers PLAN Q2)

**Needed for P1 (clear + present):**
- `MTLCreateSystemDefaultDevice`, `supportsFamily:MTLGPUFamilyMetal4`.
- `newMTL4CommandQueue`, `newCommandAllocator`, `newCommandBuffer`, `begin…/endCommandBuffer`, `commit:count:[options:]` with a feedback handler (errors).
- `MTL4RenderPassDescriptor` with a `LoadActionClear` render encoder.
- `CAMetalLayer`: `nextDrawable`, `maximumDrawableCount`, `displaySyncEnabled`, `layer.residencySet` added to the queue.
- `waitForDrawable` → commit → `signalDrawable` → `present`.
- `MTLSharedEvent` + `signalEvent:value:` for `ID3D12Fence`, with CPU waits via `waitUntilSignaledValue:timeoutMS:` / `notifyListener`.
- One `MTLResidencySet`.

**Needed for P2 (DirectX-Graphics-Samples: HelloTriangle → ModelViewer/MiniEngine):**
- Everything in P1.
- Committed + placed resources (`MTLHeapTypePlacement`).
- Residency-set add/remove/commit.
- Compute-encoder copies (buffer↔texture with footprints) and `fillBuffer`.
- `MTLTextureViewPool` for SRV/UAV views.
- `MTL4ArgumentTable` (`setAddress`, plus `setAddress:attributeStride:` for VBs) and the MSC top-level AB.
- Loading MSC metallibs via `newLibraryWithData:`, plus `MTL4Compiler` sync PSO creation. Async can wait; keep the interface async-ready.
- Render state: viewport, scissor, stencil ref, blend colour, depth bias, depth clip, cull, winding.
- Indexed / instanced draws.
- Store-resolve.
- Barriers: start with the conservative `barrierAfterQueueStages:MTLStageAll beforeStages:MTLStageAll visibilityOptions:Device` per encoder (the "reference interpreter" mode).
- Visibility-buffer occlusion queries and counter-heap timestamps (MiniEngine uses timestamps for its profiler).
- Single-draw indirect (MiniEngine particle `ExecuteIndirect`/`DispatchIndirect`).
- Our own UAV-clear kernels.

**Can wait:**

| Feature | When |
|---|---|
| Suspend/resume parallel passes | P6 planner |
| Intra-encoder and fence-level fine sync | P5 |
| ICB-based multi-draw `ExecuteIndirect` | When a game needs it |
| `MTL4Archive` / `PipelineDataSetSerializer` | P7 |
| Async `MTL4CompilerTask` | P4/P7 |
| Pipeline specialization (`Unspecialized` formats) | P7 |
| Placement sparse / reserved resources | P8, or when a game needs it (UE5 virtual textures) |
| Mesh pipelines | Only for GS/tessellation emulation or D3D12 mesh shaders |
| Acceleration structures | Out of scope |
| ML encoders, tensors | Not needed |
| Tile pipelines, imageblocks, colour-attachment mapping, rasterization-rate maps | Planner optimisations later |
| `logState` | Diagnostics, any time |

---

## 5. Note: `~/Downloads/PLAN (1).md` vs the repo's `PLAN.md`

The user asked for this diff. The repo `PLAN.md` is byte-identical to `~/Downloads/PLAN.md`. `PLAN (1).md` is a different revision:
- It lacks the 2026-12-03 review additions: the Q0 licensing gate, the fence-chain caveat, B1/B2 with and without a fence chain, the Rosetta recording-cost note, and the doubled P2–P4 estimates (it says 4–6 months, the repo says 7–10).
- **It contains a new measurement the repo version lacks:**
  - an empty or constant-colour fullscreen pass costs **0.030–0.037 ms natively** (1920x1200 RGBA16F; 3840x1200 + store = 0.053 ms) via `bench/b1_encoder.m`, against **~0.2 ms per pass under D3DMetal**, with ~100 such passes per frame in HZD;
  - the all-null frame figure is 17.4 ms (not 17.3), with the caveat that geometry still rasterizes.
- `bench/b1_encoder.m` is **not on this machine** (`bench/` is empty). The source is probably on the machine that took the M2 Pro measurements.
- **Why it matters:**
  - The native per-encoder cost (~30 µs) is far below the 0.5–1.4 ms the repo plan attributes to encoder setup. That supports the repo's caveat: most of D3DMetal's per-pass cost is sync, serialization or fence-chain stall, not tile setup.
  - So P5 (minimal sync) probably matters at least as much as P6 (merging).
  - Suspend/resume (§2.3) is mainly a way to keep parallel recording without extra encoders, rather than the big win on its own.
- **Recommendation:** merge the measurement rows into the repo PLAN.md §0, and keep the repo's review additions (Q0, caveat, estimates). Also retrieve `b1_encoder.m` into `bench/`.
