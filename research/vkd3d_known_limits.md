# vkd3d-proton: why the remaining natively-passing tests fail

Hand-written companion to the generated `vkd3d_triage.md`. Run: the write-watch PR on top of main @ bd8c337, M5 Max, macOS 27.2.1,
CrossOver 26.3 (`tests/results/vkd3d_m5max_2026-12-04-wwatch.csv`): 531/599, **478 of the 529 natively-passing**.
For each of the 51 left: what was found, and whether it looks fixable here. "Investigated" means someone looked at
the failure; "not investigated" means only the first failure line is known. Update this when a test is fixed or
looked into.

## Fixed by an open PR
| test | PR |
|---|---|
| `test_resource_retain_workaround` | #107 (deferred resource release; waiting for an HZD popcheck) |
| `test_unknown_dsv_format` | #143: PSOs with DSVFormat UNKNOWN and depth/stencil testing get pipeline variants for the bound DSV's format (lazy, cached). |
| `test_execute_indirect_state_predication` | #143: predication itself already worked; the compute half failed because each dispatch of a dispatch ExecuteIndirect had its own encoder, and the list's ~800k dispatches overran the GPU watchdog (MTL4CommandQueueError 1). They now share one compute encoder. |
| `test_bindless_heap_sm66` | #142 (DXIL typed-pad rewrite: unaligned typed buffer views) |
| `test_view_instancing` (crash) | branch `dxil-rewrites`: MSC 4.0b3 rejected `dx.op.viewID` ("unsupported instruction"), even in a shader that reads `SV_ViewID` with view instancing off. The DXIL rewrite before MSC replaces it with 0 (ViewInstancingTier is reported as not supported, so the rest of the test skips). |
| `test_shader_sm66_compute_derivatives` | branch `dxil-rewrites`: MSC 4.0b3 returns 0 for `CalculateLevelOfDetail{,Unclamped}` in stages with compute derivatives ("CalculateLOD is not supported in stages that support compute derivatives"). The rewrite computes it in CS/MS/AS from coarse derivatives of the coordinate times the texture size (GetDimensions): 0.5 * log2(max(\|ddx\|^2, \|ddy\|^2)); the clamped form clamps to the view's mips (the sampler's MinLOD/MaxLOD/bias aren't visible to the shader). Cubes are left to MSC. |
| `test_buffers_oob_behavior_{dxbc,dxil}`, `test_buffers_oob_behavior_vectorized_byte_address`, `test_undefined_read_typed_buffer_as_untyped_simple_{dxbc,dxil}` | branch `dxil-rewrites`: MSC bounds a raw (byte-address) access by its *start* offset only (`offset < size`), so the tail of a 2-4 component load/store that crosses the view's end read or wrote past it (a Store3 at byte 24 of a 32-byte view wrote byte 32). D3D checks each component. The rewrite reads the view's byte size once per raw handle (raw GetDimensions) and: loads, each component past the end reads 0 (select); stores, a store that doesn't fit becomes one scalar store per component, which MSC then checks. Handles that may be root descriptors (no size) are skipped. |
| `test_primitive_restart` | branch `prim-restart`: Metal cuts strips at the all-ones value of the index type, D3D12 at the PSO's `IBStripCutValue` (native: 0xFFFF also cuts 32-bit indices; 0xFFFFFFFF and DISABLED never cut 16-bit ones). When they differ for a strip draw (16-bit indices with DISABLED/0xFFFFFFFF; 32-bit indices with 0xFFFF), a kernel (`index_cut`, clear.rs) copies the draw's indices into a 32-bit buffer where only the D3D12 cut is all-ones, between render passes, and the draw uses that. Matching cut values and list topologies are untouched. Not handled: a 32-bit 0xFFFFFFFF index with the cut DISABLED still cuts (it can't name a real vertex); indexed ExecuteIndirect and emulated (GS/tess) pipelines keep Metal's cut; `IASetIndexBufferStripCutValue` is still ignored. |
| `test_undefined_typed_read_structured_raw_{dxbc,dxil}` | branch `typed-read-structured`: not a bounds issue. Typed SRVs of R32G32B32_{UINT,SINT,FLOAT} have no Metal texture-buffer format, so the view creation failed and the descriptor was left empty; reading it as raw/structured (what the test does) returned 0. The descriptor now keeps the GPU address and exact byte size (no texture view), so raw/structured reads see the view's bytes. Typed loads of RGB32 buffer views still have no texture. |
| `test_typed_buffers_many_objects_{dxbc,dxil}` | branch `typed-many-objects`: took 110 s alone (one Metal texture-buffer view per distinct typed descriptor, 13.5 M). Once a buffer has 1024 typed views, small ones (<= 65535 elements) share a view per 16384-element window, with the element offset and count in the descriptor's size field; the DXIL rewrite (`M4DX_REWRITE_TYPED_BOUNDS`) adds the offset and bounds the index by the count (MSC bounds typed accesses by the view's width only). Now 1.0-1.6 s (M5 Max, macOS 27.2.1, CrossOver 26.3). Needs a libdxilconv built from this patch. |
| `test_format_support` | branch `planar-nv12`: NV12/P010/P016 resources are one Metal texture per plane, so NV12 is reported (and `test_planar_video_formats` now runs all 1774 checks instead of skipping) |
| `test_fp16_rounding_behavior_legacy` | branch `fp16-rtz-d16-clear`: legacy `f32tof16` (`dx.op.legacyF32ToF16`) rounded to nearest on Metal (2.98e-8 -> 5.96e-8; D3D rounds toward zero). DXIL rewrite `F16_RTZ` (Asahi's formula): convert back; when larger in magnitude than the input, step the f16 bits one toward zero. |
| `test_depth_stencil_sampling` | branch `fp16-rtz-d16-clear`: Metal's clear load action truncates a Depth16Unorm clear value (D3D rounds to nearest); clears now pass the nearest UNORM step plus a quarter step. |
| `test_view_min_lod` | branch `min-lod-clamp`: MSC applied `ResourceMinLODClamp` to implicit-LOD sampling only, and M4DX wrote it relative to the resource rather than the view. The PE side now stores it rounded to 8 fractional bits, relative to the view's first mip, and writes a null descriptor when it is past the view's last mip. DXIL rewrite `MIN_LOD`: the shader reads the clamp through a raw-buffer GetDimensions of the same descriptor; SampleLevel's LOD becomes max(LOD, clamp) and a Load below floor(clamp) gets an out-of-range mip (returns 0), as Asahi does. |

## Metal or MSC limits (investigated)
| test | reason |
|---|---|
| `test_sampler_border_color`, `test_custom_border_color_limits{,_compute}`, `test_custom_border_color_srgb` | Metal has only three border colours (transparent black, opaque black, opaque white); no custom colours. |
| `test_combined_clip_and_cull_distances_{dxbc,dxil}` | Metal has clip distances but no cull distances. |
| `test_suballocate_small_textures_size` | Asks for D3D12's 4 KiB small-resource alignment; Apple GPU heaps align textures to at least 16 KiB. |
| `test_depth_bias_formats` | Test 4 only (D24, DepthBias 1); the D16 cases pass with the D16 clear fix (branch `fp16-rtz-d16-clear`). D24 is Depth32Float_Stencil8 on Apple GPUs, and Metal's constant depth bias for float formats scales with the primitive's depth: one unit is 2^(e-23) for exponent e (the D32 cases confirm 2^-29 at depth 1/64). D3D's D24 bias is a fixed 2^-24 per unit, so no constant scale matches across depths (passing the test needs ~32x at 1/64, which is 32x too much in [0.5, 1)). Asahi switches the hardware to integer (UNORM) bias for this; Metal doesn't expose that mode. Only a per-draw bias of z in the last pre-raster stage could match, and D3D clips before biasing. |
| `test_sample_instructions` | Test 23: hardware LOD from gradients differs. |
| `test_query_pipeline_statistics` | No per-stage counters in Metal. |
| `test_vs_instance_input_nonuniform_workarounds` (flaky: passes in some runs) | Instanced stream output: values are right but in another order (slots come from an atomic counter; the GS emulation can't see the instance). |
| `test_static_sampler_dynamic_index` | A native quirk (the first static sampler wins). |
| `test_descriptor_heap_rebind_invalidation` | Undefined behaviour (heap rebind); native-specific result. |
| `test_coverage_export_atoc_{dxbc,dxil}` | Test 9 only: exported coverage 0x2 with alpha-to-coverage on; Metal's alpha-to-coverage sample pattern differs from native's (0 samples left instead of 1). |
| `test_unusual_builtin_stage_io_dxil` | MSC converts it, but Metal's AGX compiler fails the mesh (GS emulation) pipeline: "Failed to materializeAll" (code 3). |
| `test_line_rasterization` | Test 1 only: `AntialiasedLineEnable` (smooth, alpha-antialiased lines). Metal has no smooth lines; emulation would need line-to-quad expansion and a PS alpha rewrite. vkd3d-proton marks it a bug on drivers without smooth lines. |
| `test_shader_sm62_denorm` | Test 1 (`-denorm preserve`): Apple GPUs flush fp32 denormals in add/fma even with `MTLMathModeSafe` (measured in plain MSL, M5 Max: 10 + 10 as denormal bits gives 0). No way to preserve them. |
| `test_sampler_rounding` | Linear filtering at the wrap edge: for u*256 in [255.61, 255.66] D3D's 8-bit sub-texel snap gives full weight to texel 255; Apple's sampler gives it to the wrapped texel 0 (25 of 4160 checks). Hardware sampler precision. |
| `test_shader_sm66_is_helper_lane` | Not a shader bug: MSC lowers `IsHelperLane` to `air.simd_is_helper_thread()` and `QuadReadLaneAt` to `air.quad_shuffle`, both correct. Metal clips the full-screen triangle to the 2x2 viewport in x/y (no guard band) and the clipped square is drawn as two triangles split along the y = x diagonal, so the D3D quad is shaded as two hardware quads: pixels 0-2 in lanes 0-2 with a helper in lane 3, pixel 3 alone in lane 7 with helpers in lanes 4-6 (native Metal probe, M5 Max 40-core GPU, macOS 27.2.1: same split with a 2x2 viewport on an 8x8 target; none when the triangle lies inside the viewport). Would need guard-band emulation (a larger Metal viewport, the D3D viewport folded into the last vertex stage, scissor to the D3D viewport). |

## Not supported yet (investigated)
| test | what's missing |
|---|---|
| `test_primitive_id_read_tess_geom` | Stream output after an *application* GS (only the generated pass-through GS has SO). |

## Undefined behaviour (investigated)
`test_undefined_structured_raw_read_typed_{dxbc,dxil}`: typed loads (`Buffer<T>`) of structured descriptors. M4DX reports the Apple vendor ID, so the test expects the NVIDIA rule: the structured view becomes a texel buffer whose format follows the stride (4: R32, 8: RG32, 12: RGB32, 16: RGBA32, 20/28: R32, 24: RGB32, 32: RGBA32). The shader can't see the stride (MSC's descriptor has no field for it), and Metal has no RGB32 texel format, so strides 8-32 (except 20 and 28) stay wrong: 112 of 1195 checks (M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3). Raw descriptors read as typed, and structured stride 4/20/28, pass since the TYPED_UNTYPED rewrite (dxilconv `m4dx_typed_pad.cpp`). Native AMD passes through its own `is_amd_win` branch of the test.

Fixed (same branch): `test_undefined_structured_raw_alias_*` (a raw view read and written as structured: the RAW_BOUNDS rewrite now checks structured vector accesses per component, MSC only checks their start) and `test_undefined_descriptor_heap_mismatch_types` (raw/structured descriptors read as typed now read R32 texels instead of 0). An earlier note here blamed "whole-vector vs per-component" edge checks; the test expects per-component checks for non-AMD vendors.

## Not investigated yet
Nothing left among the natively-passing tests.

## Flaky
`test_sdk_configuration*`, `test_device_factory*`: one or two of the *first* tests in a parallel run time out at
random (start-of-run load); they pass alone.
