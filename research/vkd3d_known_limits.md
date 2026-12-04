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

## Metal or MSC limits (investigated)
| test | reason |
|---|---|
| `test_sampler_border_color`, `test_custom_border_color_limits{,_compute}`, `test_custom_border_color_srgb` | Metal has only three border colours (transparent black, opaque black, opaque white); no custom colours. |
| `test_combined_clip_and_cull_distances_{dxbc,dxil}` | Metal has clip distances but no cull distances. |
| `test_view_min_lod` | Test 6+: `Load` below `ResourceMinLODClamp` must return 0. `IRCompatibilityFlagTextureMinLODClamp` is on, but MSC applies the clamp to sampling only. |
| `test_bindless_heap_sm66` | Typed buffer views (`Buffer<>`/`RWBuffer<>`) whose first element isn't 16-byte aligned. Probed 2026-12-04 (M5 Max, typedtest with FirstElement 5): MSC 4.0b3 indexes typed buffers purely from the Metal texture-buffer view, ignoring the descriptor's element pad (metadata bits 32-39, MSC's own `textureViewOffsetInElements`) and its GPU VA, for table-bound views as well as SM 6.6 heap indexing; and a view created at a 4-byte-aligned offset (Metal's API asks for 16 on every format) reads from the 16-byte-aligned address below anyway. So the element below is read/written. **HZD hits this** (Mac mini log: the stub line), so it may cause visible glitches there. Only fix left: a DXIL pass before MSC that adds the pad (from the descriptor) to typed-buffer indices. |
| `test_suballocate_small_textures_size` | Asks for D3D12's 4 KiB small-resource alignment; Apple GPU heaps align textures to at least 16 KiB. |
| `test_depth_stencil_sampling` | Test 3 (D16): comparison precision; would need D16 stored as float. |
| `test_depth_bias_formats` | D24 depth bias: Metal applies the bias at float depth scale. |
| `test_primitive_restart` | 16-bit strips: Metal always restarts at the all-ones index of the index type. |
| `test_shader_get_render_target_sample_count_{dxbc,dxil}` | `GetRenderTargetSampleCount`: MSC rejects the shader. |
| `test_sample_instructions` | Test 23: hardware LOD from gradients differs. |
| `test_query_pipeline_statistics` | No per-stage counters in Metal. |
| `test_vs_instance_input_nonuniform_workarounds` (flaky: passes in some runs) | Instanced stream output: values are right but in another order (slots come from an atomic counter; the GS emulation can't see the instance). |
| `test_typed_buffers_many_objects_{dxbc,dxil}` | Passes (262k checks) but takes 110 s alone vs 0.9 s native: one Metal texture-buffer view per distinct typed descriptor (13.5 M created). Tried sharing one view per (offset, format) running to the buffer's end, with the exact size only in the descriptor: 12 s, but MSC bounds typed accesses by the view's width, not the descriptor size, so reads past NumElements returned data (131070 failures). Needs MSC to honour the descriptor size, or shader-side bounds. |
| `test_unknown_dsv_format` | Would need per-depth-format pipeline variants. |
| `test_static_sampler_dynamic_index` | A native quirk (the first static sampler wins). |
| `test_descriptor_heap_rebind_invalidation` | Undefined behaviour (heap rebind); native-specific result. |
| `test_view_instancing` (crash) | MSC 4.0b3 rejects `dx.op.viewID` ("unsupported instruction"), so even a shader that reads `SV_ViewID` without view instancing (ViewID = 0) fails to convert; the test then crashes on the missing PSO. A fix would rewrite the DXIL (viewID -> 0) before MSC. |
| `test_{rw,}tex1d_array_reinterpretation_{sm51,dxil}` | Metal 1D textures have no mip levels (M4DX keeps level 0 of a mipmapped 1D texture, so views of other levels fail). MSC maps HLSL 1D textures to Metal `texture1d`, so height-1 2D textures can't stand in without shader changes. |
| `test_coverage_export_atoc_{dxbc,dxil}` | Test 9 only: exported coverage 0x2 with alpha-to-coverage on; Metal's alpha-to-coverage sample pattern differs from native's (0 samples left instead of 1). |
| `test_unusual_builtin_stage_io_dxil` | MSC converts it, but Metal's AGX compiler fails the mesh (GS emulation) pipeline: "Failed to materializeAll" (code 3). |
| `test_buffers_oob_behavior_{dxbc,dxil}`, `test_buffers_oob_behavior_vectorized_byte_address` | Structured buffers are bounded correctly; *raw* (byte-address) stores at or past the view's size (16 bytes here, passed correctly in the descriptor) still land. Points at MSC's bounds check for byte-address buffers (`IRCompatibilityFlagBoundsCheck` is on). |
| `test_shader_sm66_compute_derivatives` | `ddx`/`ddy` and implicit-LOD sampling work in compute, but `CalculateLevelOfDetail{,Unclamped}` returns 0: MSC 4.0b3 warns "CalculateLOD is not supported in stages that support compute derivatives" (no compatibility flag changes it; Metal itself allows `calculate_unclamped_lod` in kernels). A fix would rewrite the DXIL to compute the LOD from the derivatives and texture size. |
| `test_line_rasterization` | Test 1 only: `AntialiasedLineEnable` (smooth, alpha-antialiased lines). Metal has no smooth lines; emulation would need line-to-quad expansion and a PS alpha rewrite. vkd3d-proton marks it a bug on drivers without smooth lines. |
| `test_shader_sm62_denorm` | Test 1 (`-denorm preserve`): Apple GPUs flush fp32 denormals in add/fma even with `MTLMathModeSafe` (measured in plain MSL, M5 Max: 10 + 10 as denormal bits gives 0). No way to preserve them. |
| `test_sampler_rounding` | Linear filtering at the wrap edge: for u*256 in [255.61, 255.66] D3D's 8-bit sub-texel snap gives full weight to texel 255; Apple's sampler gives it to the wrapped texel 0 (25 of 4160 checks). Hardware sampler precision. |
| `test_fp16_rounding_behavior_legacy` | 1 value of 3.3 M: legacy (round-toward-zero) f32->f16 of a denormal result (2.98e-8 -> 0) rounds to nearest (5.96e-8) on Metal. |
| `test_derivative_hoisting_{dxbc,dxil}` | `ddx_fine`/`ddy_fine` of an input after half the quad has returned: D3D keeps returned lanes as helpers (11, -14); on Metal they drop out and the derivative comes out (6, -6.5). vkd3d-proton hoists such derivatives above the branch in its shader compiler; MSC doesn't. Native NVIDIA fails it too (the test marks it a bug there). |
| `test_shader_sm66_is_helper_lane` | 2x2 full-coverage quad: before any `discard`, `QuadReadLaneAt(v, 3)` sees lane 3 as a helper (`IsHelperLane()` true) although that pixel is live (its `InterlockedAdd` lands, so the atomics check passes). Looks like MSC's `IsHelperLane`/quad-read lowering, not coverage. Not fixable here without a shader rewrite. |

## Not supported yet (investigated)
| test | what's missing |
|---|---|
| `test_format_support` | NV12 returns E_FAIL on purpose: reporting it makes `test_planar_video_formats` create NV12 (planar) resources, which M4DX doesn't support yet. |
| `test_primitive_id_read_tess_geom` | Stream output after an *application* GS (only the generated pass-through GS has SO). |
| `test_execute_indirect_state_predication` | Predication of state-changing ExecuteIndirect. |

## Undefined behaviour (investigated)
`test_undefined_structured_raw_alias_{dxbc,dxil}`, `test_undefined_structured_raw_read_typed_{dxbc,dxil}`, `test_undefined_typed_read_structured_raw_{dxbc,dxil}`, `test_undefined_descriptor_heap_mismatch_types`: buffers read through a descriptor of another kind (raw as structured, typed as raw, ...). They match what native AMD/NVIDIA happen to do. Ours differ at the edges: vector loads/stores that straddle the end of the view are bounds-checked per component by MSC where native drops or keeps the whole vector (e.g. structured_raw_alias: 8 of 4267 checks). Same family as the raw OOB store limit above; not worth emulating unless a game needs it.

## Not investigated yet
Nothing left among the natively-passing tests.

## Flaky
`test_sdk_configuration*`, `test_device_factory*`: one or two of the *first* tests in a parallel run time out at
random (start-of-run load); they pass alone.
