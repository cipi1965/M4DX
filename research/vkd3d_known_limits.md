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
| `test_format_support` | branch `planar-nv12`: NV12/P010/P016 resources are one Metal texture per plane, so NV12 is reported (and `test_planar_video_formats` now runs all 1774 checks instead of skipping) |
| `test_fp16_rounding_behavior_legacy` | branch `fp16-rtz-d16-clear`: legacy `f32tof16` (`dx.op.legacyF32ToF16`) rounded to nearest on Metal (2.98e-8 -> 5.96e-8; D3D rounds toward zero). DXIL rewrite `F16_RTZ` (Asahi's formula): convert back; when larger in magnitude than the input, step the f16 bits one toward zero. |
| `test_depth_stencil_sampling` | branch `fp16-rtz-d16-clear`: Metal's clear load action truncates a Depth16Unorm clear value (D3D rounds to nearest); clears now pass the nearest UNORM step plus a quarter step. |
| `test_sampler_rounding` | branch `sampler-rounding`: not a hardware limit. Only Test 0 (point sampling) failed, 25 of 4160 checks: for u*512 in [255.61, 256) on the 2-texel CLAMP texture D3D's default rule rounds the address to 8-bit sub-texel fixed point first (to texel 1); Apple's sampler truncates (texel 0). The test accepts truncation when the driver reports `D3D12_OPTIONS19.PointSamplingAddressesNeverRoundUp`, which describes exactly that behaviour, and D3DMetal 4.0b3 reports it (its run prints "Driver exposes PointSamplingAddressesNeverRoundUp" and passes all 4160). M4DX now reports it too; linear filtering and Gather already passed. |

## Fixed only with an opt-in rewrite
These rewrites cost GPU time in every shader that uses the feature they fix (HZD replay A/B, Matteo,
2026-12-05), so they are off unless their switch is `1` (`dxilconv::rw::OPT_IN`); an explicit
`M4DX_DXIL_REWRITE` mask that names the bit also turns one on. Off, the shaders are the same as without
the rewrite.
| test | switch | what it does |
|---|---|---|
| `test_view_min_lod` | `M4DX_MIN_LOD=1` (bit 16, MIN_LOD) | MSC applies `ResourceMinLODClamp` to implicit-LOD sampling only. The rewrite reads the clamp from the descriptor: SampleLevel's LOD becomes max(LOD, clamp) and a Load below floor(clamp) returns 0 (as Asahi does). The PE-side part is always on (no GPU cost): the clamp is stored rounded to 8 fractional bits, relative to the view's first mip, and a clamp past the view's last mip writes a null descriptor. That alone takes the test from 21 failed checks to 7 (Test 6+: SampleLevel/Load below the clamp); with the switch it passes. |
| `test_sampler_border_color`, `test_custom_border_color_limits{,_compute}`, `test_custom_border_color_srgb` | `M4DX_CUSTOM_BORDER=1` (bit 17, CUSTOM_BORDER) | Metal has only three border colours; the rewrite blends an opaque-white twin sampler's sample with the transparent-black one by the border colour (#168). Off, root signatures and descriptors are also as without it. |
| `test_typed_buffers_many_objects_{dxbc,dxil}` | `M4DX_TYPED_BOUNDS=1` (bit 19, TYPED_BOUNDS) | Functionally right without it, but one Metal texture-buffer view per distinct typed descriptor (13.5 M) takes ~110 s and times out. With the switch, once a buffer has 1024 views, small typed views share one Metal view per 16384-element window and carry their element offset and count in the descriptor's size field; the typed-pad pass adds the offset and bounds the index by the count (~1 % GPU on HZD: every typed access pays it). The device's shared-view mode (`M4DX_DEVICE_TYPED_BOUNDS`) follows the bit; off, descriptors and shaders are as without it. Both tests then take ~1.2 s. |
| `test_undefined_descriptor_heap_mismatch_types` | `M4DX_TYPED_UNTYPED=1` (bit 21, TYPED_UNTYPED) | Typed loads (`Buffer<T>.Load`) of raw or structured descriptors (undefined in D3D12) read 0 on MSC: those descriptors have no texture-buffer view. With the switch, each typed handle does one typed GetDimensions; width 0 means no view, and a 32-bit typed load then reads `(dword[i], 0, 0, 1)` through the raw alias, as native drivers and vkd3d-proton do (~1.9 % GPU on HZD: every typed handle pays the check). Also takes `test_undefined_structured_raw_read_typed_*` from 396 failed checks to 112 (see "Undefined behaviour"). Works together with `M4DX_TYPED_BOUNDS=1`. |

## Metal or MSC limits (investigated)
| test | reason |
|---|---|
| `test_combined_clip_and_cull_distances_{dxbc,dxil}` | Metal has clip distances but no cull distances. |
| `test_suballocate_small_textures_size` | Asks for D3D12's 4 KiB small-resource alignment; Apple GPU heaps align textures to at least 16 KiB. |
| `test_depth_bias_formats` | Test 4 only (D24, DepthBias 1); the D16 cases pass with the D16 clear fix (branch `fp16-rtz-d16-clear`). D24 is Depth32Float_Stencil8 on Apple GPUs, and Metal's constant depth bias for float formats scales with the primitive's depth: one unit is 2^(e-23) for exponent e (the D32 cases confirm 2^-29 at depth 1/64). D3D's D24 bias is a fixed 2^-24 per unit, so no constant scale matches across depths (passing the test needs ~32x at 1/64, which is 32x too much in [0.5, 1)). Asahi switches the hardware to integer (UNORM) bias for this; Metal doesn't expose that mode. Only a per-draw bias of z in the last pre-raster stage could match, and D3D clips before biasing. |
| `test_sample_instructions` | Test 23: hardware LOD from gradients differs. |
| `test_query_pipeline_statistics` | No per-stage counters in Metal. |
| `test_vs_instance_input_nonuniform_workarounds` (flaky: passes in some runs) | Instanced stream output: values are right but in another order (slots come from an atomic counter; the GS emulation can't see the instance). |
| `test_static_sampler_dynamic_index` | A native quirk (the first static sampler wins). |
| `test_descriptor_heap_rebind_invalidation` | Undefined behaviour (heap rebind); native-specific result. |
| `test_coverage_export_atoc_{dxbc,dxil}` | Test 9 only: exported coverage 0x2 with alpha-to-coverage on; Metal's alpha-to-coverage sample pattern differs from native's (0 samples left instead of 1). |
| `test_line_rasterization` | Test 1 only: `AntialiasedLineEnable` (smooth, alpha-antialiased lines). Metal has no smooth lines; emulation would need line-to-quad expansion and a PS alpha rewrite. vkd3d-proton marks it a bug on drivers without smooth lines. |
| `test_shader_sm62_denorm` | Test 1 (`-denorm preserve`): Apple GPUs flush fp32 denormals in add/fma even with `MTLMathModeSafe` (measured in plain MSL, M5 Max: 10 + 10 as denormal bits gives 0). No way to preserve them. |
| `test_shader_sm66_is_helper_lane` | Not a shader bug: MSC lowers `IsHelperLane` to `air.simd_is_helper_thread()` and `QuadReadLaneAt` to `air.quad_shuffle`, both correct. Metal clips the full-screen triangle to the 2x2 viewport in x/y (no guard band) and the clipped square is drawn as two triangles split along the y = x diagonal, so the D3D quad is shaded as two hardware quads: pixels 0-2 in lanes 0-2 with a helper in lane 3, pixel 3 alone in lane 7 with helpers in lanes 4-6 (native Metal probe, M5 Max 40-core GPU, macOS 27.2.1: same split with a 2x2 viewport on an 8x8 target; none when the triangle lies inside the viewport). Would need guard-band emulation (a larger Metal viewport, the D3D viewport folded into the last vertex stage, scissor to the D3D viewport). |

## Not supported yet (investigated)
| test | what's missing |
|---|---|
| `test_primitive_id_read_tess_geom` | Stream output after an *application* GS (only the generated pass-through GS has SO). |

## Undefined behaviour (investigated)
`test_undefined_structured_raw_read_typed_{dxbc,dxil}`: typed loads (`Buffer<T>`) of structured descriptors. M4DX reports the Apple vendor ID, so the test expects the NVIDIA rule: the structured view becomes a texel buffer whose format follows the stride (4: R32, 8: RG32, 12: RGB32, 16: RGBA32, 20/28: R32, 24: RGB32, 32: RGBA32). The shader can't see the stride (MSC's descriptor has no field for it), and Metal has no RGB32 texel format, so strides 8-32 (except 20 and 28) stay wrong: 112 of 1195 checks (M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3). Raw descriptors read as typed, and structured stride 4/20/28, pass with the opt-in TYPED_UNTYPED rewrite (`M4DX_TYPED_UNTYPED=1`, dxilconv `m4dx_typed_pad.cpp`). Native AMD passes through its own `is_amd_win` branch of the test.

Fixed (same branch): `test_undefined_structured_raw_alias_*` (a raw view read and written as structured: the RAW_BOUNDS rewrite now checks structured vector accesses per component, MSC only checks their start) (default on); `test_undefined_descriptor_heap_mismatch_types` only with `M4DX_TYPED_UNTYPED=1` (raw/structured descriptors read as typed then read R32 texels instead of 0). An earlier note here blamed "whole-vector vs per-component" edge checks; the test expects per-component checks for non-AMD vendors.

## Not investigated yet
Nothing left among the natively-passing tests.

## Flaky
`test_sdk_configuration*`, `test_device_factory*`: one or two of the *first* tests in a parallel run time out at
random (start-of-run load); they pass alone.
