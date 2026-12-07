<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Classic Metal vs Metal 4: does the same shader cost more GPU time through the MTL4 pipeline or queue? (topic `shader`)

**Question.** On the M2 Pro (Apple8), both Metal 4 stacks do ~22 % more GPU work per HZD frame than D3DMetal 3.0
(classic Metal). Is any of that in the shaders themselves? Two things could matter:
- the pipeline is built through `MTL4Compiler` instead of the classic `MTLDevice` calls;
- it runs from an `MTL4CommandQueue` with MTL4 encoders and argument tables instead of a classic queue.

**Answer: no.** Across six workloads, every arm of the 2x2 is within **±0.2 %** of classic/classic, on both the M2 Pro
and the M5 Max. Every arm's output is bit-identical to classic/classic, and the pipelines report the same properties.
The 22 % is not in shader code generation or shader execution behind the MTL4 API. It has to come from elsewhere:
per-encoder, barrier or draw overhead, synchronisation, or work that M4DX and D3DMetal 4 add.

Machines:
- **M2 Pro 16-core GPU (Apple8), 32 GB, macOS 27.0.1**
- **M5 Max 40-core GPU, macOS 27.2.1** (control)

Bench: `bench/shaderbench.m`, plus `bench/shaderbench_msc.hlsl` for the MSC workload.

## The arms

| Arm | Pipeline built with | Encoded on |
|---|---|---|
| CC | classic `newRenderPipelineStateWithDescriptor` / `newComputePipelineStateWithFunction` | `MTLCommandQueue`, classic encoders (`setBuffer`/`setTexture`/`setSamplerState`) |
| CM | classic (**what M4DX does today**: `pso_cache.rs`, `pipeline.rs`) | `MTL4CommandQueue`, MTL4 encoders, `MTL4ArgumentTable` |
| MC | `MTL4Compiler` + `MTL4Render/ComputePipelineDescriptor` + `MTL4LibraryFunctionDescriptor` | `MTLCommandQueue`, classic encoders |
| MM | `MTL4Compiler` (as above) | `MTL4CommandQueue` |
| LM | `MTL4Compiler`, with the **library** also from `MTL4Compiler newLibraryWithDescriptor` (source workloads only) | `MTL4CommandQueue` |

CC, CM, MC and MM all use the same `MTLLibrary`: `newLibraryWithSource` with default options, or `newLibraryWithURL` for
the MSC metallib. CC and CM share one PSO object, and so do MC and MM.

**Can each PSO be used in the other API's encoder? Yes, both ways.**
- The protocols are shared (`id<MTLRenderPipelineState>`, `id<MTLComputePipelineState>`).
- With `MTL_DEBUG_LAYER=1`, one arm per process, all five arms ran every workload on both machines without a
  validation message. Outputs were identical.
- That includes an MTL4-compiled render PSO in a classic render encoder with a Depth32Float attachment.
  `MTL4RenderPipelineDescriptor` has no depth or stencil format, and the classic validation layer accepts this.

## Results

The ratio is arm Mcycles / CC Mcycles. It is the median of the per-round paired ratios over 22 rounds (2 runs × 11
rounds), with the min–max range in brackets. Mcycles is per command buffer: GPU ms × MHz / 1000. "n" is the calibrated
size: loop count, layers, or threadgroups.

**M2 Pro (Apple8)**, 1398 MHz in every block (the top P-state); 22/22 rounds kept.

| Workload (n) | CC µs | CC Mcycles | CM | MC | MM | LM |
|---|---|---|---|---|---|---|
| alu_frag (79 iters) | 1986 | 2.776 | 1.0010 [1.000, 1.002] | 1.0000 [1.000, 1.000] | 1.0005 [1.000, 1.002] | 1.0006 [1.000, 1.002] |
| tex_frag (7 samples) | 1956 | 2.734 | 0.9995 [0.981, 1.014] | 0.9991 [0.973, 1.012] | 0.9982 [0.972, 1.024] | 0.9975 [0.983, 1.011] |
| vtx_draw (2 layers, 1.04 M tris) | 1568 | 2.193 | 0.9982 [0.992, 1.006] | 0.9994 [0.995, 1.002] | 0.9983 [0.992, 1.002] | 0.9978 [0.993, 1.000] |
| reg_cs (1 iter) | 4979 | 6.960 | 0.9991 [0.998, 1.006] | 1.0001 [0.986, 1.001] | 0.9989 [0.985, 1.000] | 0.9988 [0.989, 1.000] |
| tgm_cs (40 iters) | 1970 | 2.754 | 1.0000 [0.999, 1.000] | 0.9999 [1.000, 1.000] | 0.9998 [0.999, 1.000] | 1.0000 [0.999, 1.001] |
| msc_cs (MSC 4.0b3, 1.10 M threads) | 1999 | 2.795 | 1.0000 [1.000, 1.000] | 1.0000 [1.000, 1.000] | 0.9999 [0.992, 1.000] | — |

**M5 Max (control)**, 1620 MHz in every block; 22/22 rounds kept.

| Workload (n) | CC µs | CC Mcycles | CM | MC | MM | LM |
|---|---|---|---|---|---|---|
| alu_frag (402) | 1999 | 3.238 | 1.0000 [0.993, 1.006] | 1.0000 [0.994, 1.009] | 1.0000 [0.999, 1.012] | 1.0000 [0.994, 1.005] |
| tex_frag (18) | 1951 | 3.161 | 1.0004 [0.997, 1.005] | 1.0003 [0.994, 1.004] | 0.9998 [0.995, 1.010] | 1.0003 [0.996, 1.005] |
| vtx_draw (6 layers) | 1912 | 3.097 | 0.9991 [0.988, 1.006] | 0.9995 [0.986, 1.014] | 1.0000 [0.989, 1.014] | 0.9995 [0.989, 1.007] |
| reg_cs (5) | 1944 | 3.149 | 0.9995 [0.977, 1.024] | 1.0007 [0.977, 1.030] | 0.9993 [0.982, 1.021] | 1.0000 [0.982, 1.005] |
| tgm_cs (202) | 1994 | 3.231 | 0.9999 [0.990, 1.022] | 1.0000 [0.990, 1.006] | 0.9998 [0.991, 1.000] | 0.9999 [0.994, 1.004] |
| msc_cs (4.58 M threads) | 2000 | 3.240 | 0.9998 [0.987, 1.019] | 1.0000 [0.988, 1.022] | 1.0000 [0.982, 1.021] | — |

The two runs per machine agree. In the first M2 Pro run, the MTL4-queue arms of alu_frag took ~+3 µs per command
buffer (+0.15 %). In the second run the gap was +0.0–0.1 %. Even taken at face value, that is a few µs per command
buffer, not a per-shader cost.

**Correctness:**
- Every arm's output (render target read back, or compute buffer) is **bit-identical** to CC on both machines.
- That holds for every workload, including alu_frag's `sin`/`exp2` under the default fast math.
- The output is checked to be fully written: no poison words left.

**Pipeline properties:** identical on every path (classic, MTL4Compiler, MTL4Compiler + MTL4 library) on both machines.

| Pipeline | maxTotalThreadsPerThreadgroup | threadExecutionWidth | staticThreadgroupMemoryLength | supportIndirectCommandBuffers | shaderValidation |
|---|---|---|---|---|---|
| reg_cs | 1024 | 32 | 0 | 0 | 2 (disabled) |
| tgm_cs | 1024 | 32 | 16384 | 0 | 2 |
| msc_cs | 64 (from numthreads) | 32 | 0 | 0 | 2 |
| render PSOs | 0 (n/a) | — | — | 0 | 2 |

## Compile-path defaults

Defaults are read with KVC from freshly made descriptors (the bench prints them). They are the same on both machines.
- **`MTLCompileOptions`:**
  - mathMode = 2 (Fast), mathFloatingPointFunctions = 0 (Fast), optimizationLevel = 0 (Default),
    preserveInvariance = NO, languageVersion = 4.0.
  - These options belong to the *library*, which both pipeline paths share.
  - The LM arm uses `MTL4LibraryDescriptor` with `options = nil`. It produced bit-identical alu_frag output and the
    same timing, so the MTL4Compiler library path uses the same default math mode.
  - For MSC metallibs, the math semantics are fixed in the AIR by MSC (M4DX: `DisableNanInfOptimization`). Neither
    pipeline path can change them.
- **Compute descriptors:** classic and MTL4 agree on every field they share:
  - `threadGroupSizeIsMultipleOfThreadExecutionWidth` = NO, `maxTotalThreadsPerThreadgroup` = 0;
  - indirect command buffers off;
  - binary linking / adding binary functions off;
  - `forwardProgressUsage`, `contentionRelief` and `optimizeForPersistentKernel` = 0 (all new in macOS 27).

  Classic `maxCallStackDepth` = 1 has no MTL4 equivalent.
- **Render descriptors:** they agree on rasterSampleCount = 1, alpha-to-coverage off, rasterization on, amplification = 1,
  topology unspecified, ICB support off, binary linking off. MTL4 additionally has
  `colorAttachmentMappingState` = Identity and no depth/stencil format.
- **`MTL4PipelineOptions`:** nil by default (shaderValidation = default, shaderReflection = none).
  `MTL4CompilerTaskOptions`: no lookup archives.
- **No default differs in a way that could change codegen.** The one visible behavioural difference is the
  depth/stencil format, which MTL4 leaves out of the pipeline and the classic path bakes in. It changed nothing here.

## Method

- **Workloads.** One encoder with one draw or dispatch per command buffer, so there are no differences in implicit
  serialisation between APIs. Each size is calibrated on CC to ~2 ms per command buffer.
  - **alu_frag:** full-screen triangle, 1920x1080 RGBA16F, dependent fma/fract/sin/exp2 loop.
  - **tex_frag:** full-screen, N rotated, anisotropically scaled samples of a 2048² RGBA8 mipmapped texture
    (trilinear, maxAnisotropy 16).
  - **vtx_draw:** 518 400 ~1 px triangles per layer, procedural positions plus a jitter-buffer read and a
    mat4/normalize loop in the vertex shader, depth test on, 1920x1080 RGBA8 + D32F.
  - **reg_cs:** 32 float4 kept live per thread, 1 M threads, threadgroups of 64.
    - On the M2 Pro even one iteration takes 5 ms, which suggests heavy spilling.
    - maxTotalThreadsPerThreadgroup stays at 1024 on both paths.
  - **tgm_cs:** 16 KB of threadgroup memory, 256 threads, a write/barrier/read loop.
  - **msc_cs:** `bench/shaderbench_msc.hlsl`.
    - Compiled with DXC 1.10 (`tools/compile-hlsl.sh cs_6_0`), then MSC 4.0b3 `metal-shaderconverter` with M4DX's
      compatibility flags (`--boundsCheck --textureMinLODClamp --samplerLODBias --disableNanInfOptimization`).
    - Bound as MSC expects: a 24-byte top-level argument buffer at buffer(2) holding `{gpuVA, 0, size}` for u0.
- **Resources and binding:**
  - All resources are untracked and sit in one residency set, attached to both queues.
  - Classic binds with `set*Buffer/Texture/SamplerState`. MTL4 uses one `MTL4ArgumentTable` per workload, with
    addresses and resource IDs.
- **Timing:**
  - Each sample is encoded, committed and waited for, so samples never overlap.
  - GPU time comes from `MTLCommandBuffer` or `MTL4CommitFeedback` `GPUStartTime`/`GPUEndTime`.
  - A block is 2 warm-up samples plus 10 measured ones, and the block's median is used.
  - The block's clock is the IOReport P-state residency while active (`bench/gpufreq.h`).
- **Rounds:**
  - 11 rounds per run, 2 runs per machine. The arm order rotates every two rounds and reverses every other round.
  - A round is dropped if its arms' clocks differ by >10 %. None were: every block ran at the top P-state.
  - There was a 2 s heat phase first and a 0.5 s heat per workload.
- **Correctness:** one sample per arm, with the output poisoned beforehand, read back and compared bit for bit with CC.
  The FNV hash is printed.
- **Build:** see the header of `bench/shaderbench.m`. It links `-lIOReport -framework CoreFoundation` and includes
  `gpufreq.h`; it does not link `gpufreq.c`, which has its own `main`. Built on the M5 Max and copied to the M2 Pro.

## Conclusions

1. **On Apple8, no classic pipeline or queue API is cheaper for shader execution.** Classic vs MTL4Compiler pipeline
   creation and classic vs MTL4 queue/encoders/argument tables are all within ±0.2 % on the M2 Pro, and also on the
   M5 Max. That covers ALU, texture-sampling, vertex/primitive-bound, register-pressure, threadgroup-memory and
   MSC-converted shaders.
   - The compiled code is evidently the same: identical outputs, identical PSO properties, same timing.
   - The MTL4 argument-table path adds no measurable per-shader cost over classic `set*` binding, including for
     sampled textures.
2. **M4DX already mixes the two APIs.** It builds classic PSOs and runs them in MTL4 encoders (arm CM), and that is as
   fast as either pure path. Both directions are legal and validation-clean:
   - classic PSO in an MTL4 encoder;
   - MTL4Compiler PSO in a classic encoder.

   Switching M4DX's pipeline creation to `MTL4Compiler`, or back, would not change GPU time. Pick it for CPU and
   compile-time reasons only.
3. **No compile-path default needs changing.** Math mode, optimisation level and pipeline options default the same.
   MSC fixes the math semantics in the metallib anyway.
4. **Where to look instead for the Apple8 gap.** Not the shader cost. The candidates are per-encoder/per-pass costs
   (load/store, the encoder fixed cost in `research/cost_model.md`), barriers and fences, draw or dispatch submission
   overhead in the MTL4 encoders, and occupancy effects from concurrent dispatch in MTL4 compute encoders versus
   serial classic ones. This bench deliberately excluded all of these with one draw or dispatch per command buffer.

**Limits:**
- Each workload is one small synthetic shader, and the MSC shader is a compute shader with a single root UAV.
  HZD-sized shaders, descriptor-heap (bindless) access through MSC's heap argument buffers, and stage-in vertex fetch
  were not covered.
- All timings were taken at the top clock.
- A per-command-buffer difference of a few µs would not show up here.
