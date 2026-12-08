<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# vkd3d-proton conformance: M4DX vs D3DMetal 4.0b3 vs D3DMetal 3.0 (2026-12-08)

**Machine: M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**, on AC power (checked before and after every run).

**Summary.** On vkd3d-proton's d3d12 test binary (599 tests), M4DX main 96c0858 passes **560**, D3DMetal 4.0b3
**446** and D3DMetal 3.0 **367**. Of the 529 tests that pass natively (RX 6700 XT), M4DX passes **505**, 4.0b3
**401** and 3.0 **332**. M4DX passes 123 tests that 4.0b3 fails, and 4.0b3 passes 9 that M4DX fails. Part of
M4DX's lead is in tests where M4DX reports a feature as unsupported (ray tracing, mesh shaders, sampler feedback,
view instancing, ...). The test then skips those checks and still counts as a pass. With such passes left out, M4DX
still leads 4.0b3 by 79 to 6 natively-passing tests (see "Strict pass" below). 4.0b3 is a clear step up from 3.0:
it passes 87 tests that 3.0 fails and fails 8 that 3.0 passes.

## Method

- **Same harness, binaries and conditions for all three arms.** `tools/run-vkd3d.py` from origin/main 96c0858, `-j 6`,
  60 s per-test timeout, one process per test. The binaries are `d3d12.exe` + `d3d12_tests.h` from the PC
  session's draft release `win-tests-20261204` (the local copy every earlier run used). The reference is
  `tests/win/vkd3d_native_rx6700xt.csv` (599 tests, 529 pass natively), the same file as the release's
  `vkd3d_native_results.csv`.
- **One arm at a time.** Order M, G4, G3, back to back (16:26-16:39), each holding `gpu.lock`, which was
  released between arms. No other vkd3d run was active at the start of any arm. Load average was 5-9.
- **Fresh bottles**, created for this run with `cxbottle --create --template win10_64`: `m4dx-conf-m`,
  `m4dx-conf-g4` and `m4dx-conf-g3`. Each has AeDebug `Auto`=1 and `Debugger`="" (HKLM, both views) and
  `HKCU\Software\Wine\WineDbg ShowCrashDialog`=0, checked in `system.reg`/`user.reg` before the runs. winedbg is
  disabled (`winedbg.exe=d`) and `tools/bottle-watchdog.sh` ran for each arm (it killed nothing). No dialogs appeared.

| arm | backend | how it was selected |
|---|---|---|
| M | M4DX origin/main **96c0858** | `tools/build.sh` in a worktree, `tools/install-bottle.sh m4dx-conf-m`, run from that worktree (log banner `m4dx: pe 96c08588c581 unix 96c08588c581`) |
| G4 | D3DMetal **4.0b3** | bottle with no M4DX DLLs, `CX_ROOT=<cx-gptk4b3 clone>` (the APFS clone from `research/gptk4b3.md`, only `apple_gptk` replaced), `CX_GRAPHICS_BACKEND=d3dmetal`, `CX_APPLEGPTK_LIBD3DSHARED_PATH=<clone>/lib64/apple_gptk/external/libd3dshared.dylib`, `WINEDLLOVERRIDES="d3d12,dxgi,d3d11=b;nvapi64,nvapi=d"` |
| G3 | D3DMetal **3.0** (CrossOver 26.3 as shipped) | as G4 but without `CX_ROOT`, with the app's own `libd3dshared.dylib` |

**Keeping M4DX out of the D3DMetal arms.** `tools/run-in-bottle.sh`, which `run-vkd3d.py` calls for every test,
sets `WINEDLLPATH=$ROOT/out:$ROOT/out/x86_64-windows:...`. Here `$ROOT` is the checkout the script runs from, whose
`out/x86_64-windows` holds M4DX's `d3d12.dll`/`dxgi.dll`. When `WINEDLLOVERRIDES` is unset, the script also defaults
to `d3d12,dxgi,d3d11=n,b`. So the D3DMetal arms ran `run-vkd3d.py` from a copy of `tools/` alone, in a directory with
no `out/`. Its `WINEDLLPATH` entries for M4DX then point to nothing. `WINEDLLOVERRIDES` was set explicitly to builtin
(`=b`), which the script keeps (it appends only `;winedbg.exe=d`). The bottles' `system32` hold only Wine's
placeholder `d3d12.dll`/`dxgi.dll` (92 KB).

**Proof of the loaded backend.** During each arm, a sampler ran `lsof` every second on the running `d3d12.exe` test
processes and recorded the graphics images they mapped (`research/gptk4b3.md`'s method; D3DMetal was only observed,
not disassembled or copied):
- **M:** `<worktree>/out/x86_64-unix/m4dxbridge.so`, `out/x86_64-unix/libdxilconv.dylib`,
  `out/x86_64-windows/m4dxbridge.dll`, M4DX's `d3d12.dll`/`dxgi.dll` from the bottle's system32, and MSC 4.0b3
  from the toolchain. No D3DMetal image.
- **G4:** only clone paths: `<clone>/lib64/apple_gptk/external/D3DMetal.framework/Versions/A/D3DMetal` (with its
  `libdxilconv`, `libmetalirconverter`, `libdxccontainer` and `default.metallib`), `<clone>/.../libd3dshared.dylib`,
  and `<clone>/.../x86_64-windows/{d3d12,d3d12core,dxgi}.dll`. Nothing from `/Applications/.../apple_gptk`, and no
  M4DX image.
- **G3:** `/Applications/CrossOver.app/.../apple_gptk/external/D3DMetal.framework/.../D3DMetal`, the app's
  `libd3dshared.dylib` and `apple_gptk/wine/x86_64-windows/{d3d12,dxgi}.dll`. There is no `d3d12core.dll`, which
  matches 3.0. No clone image and no M4DX image.
- The framework `Info.plist` versions are 3.0 (app) and 4.0b3 (clone).

## Results

| arm | pass | fail | crash | timeout | skip | pass of 529 natively passing | strict pass of 529 |
|---|---|---|---|---|---|---|---|
| M  M4DX 96c0858 | **560** | 30 | 4 | 5 | 0 | **505** | **395** |
| G4 D3DMetal 4.0b3 | **446** | 122 | 15 | 16 | 0 | **401** | **355** |
| G3 D3DMetal 3.0 | **367** | 182 | 24 | 26 | 0 | **332** | **293** |

(of 599; CSVs: `tests/results/vkd3d_m5max_2026-12-08-{m4dx,d3dmetal4b3,d3dmetal3}.csv`, raw first runs.)

**Strict pass**: the test passes *and* skips no more checks than it does natively. vkd3d-proton tests skip
sub-checks when the device reports a feature as unsupported. The harness counts a test with at least one executed
check and no failure as a pass. M4DX reports, for example, no ray tracing, mesh shaders, sampler feedback or view
instancing, so 180 of its passes contain skips (110 of them more skips than native). D3DMetal advertises more and
then fails some of those tests outright (99 of 4.0b3's passes contain skips, 85 of 3.0's). The "pass" column
measures what an app would see: a correct "not supported" is better than a wrong result. The strict column counts
only full coverage.

**Timeout reruns.** Every timeout that differs between arms (another arm passes the test) was rerun once, with the
same harness, `-j 6` and the lock held:
- M (2): `typed_buffers_many_objects_{dxbc,dxil}` time out again. This is a known limit: 13.5 M texture-buffer
  views; it passes with the opt-in `M4DX_TYPED_BOUNDS=1` (`research/vkd3d_known_limits.md`).
- G4 (14): `sdk_configuration_creation` and `sdk_configuration_set_sdk_path` **pass on the rerun (flakes)**. The
  other 12 time out again: the fence stress, wait and multiple-wait tests, `object_interface`,
  `raytracing_huge_dispatch`, `gs_topology_mismatch_{dxbc,dxil}` and `unused_attachments_mix_and_match`.
- G3 (24): 23 time out again. `sdk_configuration_set_sdk_path` crashes on the rerun.
- Flake-adjusted, G4 is 448 pass, 403 of 529. No other number changes.

Wall time per arm: M 2 min 16 s, G4 4 min 15 s, G3 5 min 41 s. Most of the difference is 60 s timeouts.

## Differences by area

Test counts where the first arm passes and the second does not (all 599 tests; area = `tests/vkd3d_tests.csv`
feature, as in `tools/vkd3d_triage.py`):

| area | M not G4 | G4 not M | M not G3 | G3 not M | G4 not G3 | G3 not G4 |
|---|---|---|---|---|---|---|
| device/queue/fence | 17 | 1 | 20 | 1 | 4 | 1 |
| ray tracing | 9 |  | 21 |  | 12 |  |
| PSO/shaders | 14 |  | 15 |  | 1 |  |
| MSAA/resolve | 6 |  | 15 |  | 9 |  |
| tiled resources | 8 |  | 11 |  | 3 |  |
| tessellation | 9 |  | 9 |  |  |  |
| shader model 6.x | 8 |  | 9 |  | 2 | 1 |
| command lists/draws | 4 | 2 | 11 | 2 | 7 |  |
| resources/heaps | 6 |  | 9 |  | 4 | 1 |
| buffers/upload | 5 | 2 | 8 | 2 | 4 | 1 |
| descriptor heaps/tables | 2 | 1 | 11 |  | 12 | 2 |
| depth/stencil | 5 |  | 4 |  |  | 1 |
| UAV/compute | 2 |  | 6 | 1 | 4 | 1 |
| copies | 2 |  | 6 |  | 4 |  |
| barriers/aliasing | 3 |  | 3 |  |  |  |
| textures/samplers | 3 | 1 | 3 |  | 1 |  |
| variable rate shading |  |  | 6 |  | 6 |  |
| clears | 2 |  | 3 |  | 1 |  |
| exclusive fullscreen | 2 |  | 3 |  | 1 |  |
| sampler feedback |  |  | 5 |  | 5 |  |
| clip/cull distance | 2 |  | 2 |  |  |  |
| geometry shader | 2 |  | 2 |  |  |  |
| indirect draws/dispatch | 1 |  | 3 |  | 2 |  |
| queries | 2 |  | 2 |  |  |  |
| root signature | 2 |  | 2 |  |  |  |
| shader instructions | 2 | 1 | 2 | 1 |  |  |
| render targets/blend | 1 | 1 | 2 |  | 2 |  |
| stream output | 1 |  | 2 |  | 1 |  |
| DirectStorage | 1 |  | 1 |  |  |  |
| mesh shaders | 1 |  | 1 |  |  |  |
| rasterizer ordered views | 1 |  | 1 |  |  |  |
| DXVK interop |  |  | 1 |  | 1 |  |
| video |  |  | 1 |  | 1 |  |
| **total** | 123 | 9 | 200 | 7 | 87 | 8 |

Natively passing only: M passes 110 that G4 doesn't (79 strictly), and G4 passes 6 that M doesn't. Against G3,
M leads 177 to 4 (124 strictly).

### Notable differences, M4DX vs D3DMetal 4.0b3

- **Fences and device lifetime (17 tests, 4.0b3 behind).** On 4.0b3 the fence deadlock-stress, `fence_wait_multiple*`
  and `fence_wait_robustness*` tests time out (all reproduced on the rerun). `cpu_signal_fence` gets
  WAIT_TIMEOUT (0x102) where it expects success, and `object_interface` hangs. `object_interface_null_cases` and
  `fence_wait_robustness_shared` crash. Six 4.0b3 failures begin with an `ID3D12Device has N references left` leak
  check (`create_heap`, `aliasing_barrier`, ...); on 3.0 there are 39.
- **PSO validation and creation (14).** 4.0b3 creates PSOs and root-signature ranges that D3D12 must reject
  (hr 0 / "Unexpected success"): `create_graphics_pipeline_state`, `mismatching_pso_stages`,
  `integer_blending_pipeline_state`, `shader_io_mismatch` and `descriptor_range_validation`. It crashes in
  `create_pipeline_state`, `render_target_support_validation` and `unusual_builtin_stage_io_dxbc`. Its
  `get_cached_blob` returns an empty blob, and `pipeline_library` fails a refcount check. Rendering:
  `dual_source_blending_*`, `primitive_restart` (strip cut values), `unusual_builtin_stage_io_dxil`.
- **Tessellation / GS (11).** 4.0b3 fails `quad_tessellation_*`, `line_tessellation_*` and
  `tessellation_read_tesslevel`. These read their results through stream output, which M4DX implements itself
  (`so.rs`). On 4.0b3 the first vertex read back is all zeros. `quad_tessellation_wrong_pso_topology_*` crashes, and
  `gs_topology_mismatch_*` times out.
- **Shader semantics that M4DX fixes with DXIL rewrites or its own paths:** `buffers_oob_behavior_{dxbc,dxil}` (raw
  bounds checked per component), `fp16_rounding_behavior_legacy`, `depth_stencil_sampling` (D16 clear rounding),
  `shader_sm66_compute_derivatives`, `derivative_hoisting_*`, `coverage_export_atoc_*`,
  `combined_clip_and_cull_distances_*`. These pass on M4DX with full coverage and fail on both D3DMetal versions,
  which are built on the same MSC family, so they are MSC behaviours that M4DX works around, not Metal limits.
  `stencil_export_*`, `sv_barycentric`, `denorm_behavior_dxil` and `buffers_oob_behavior_vectorized_byte_address`
  also fail on both D3DMetal versions; M4DX passes them, but with some checks skipped.
- **Resources, copies, clears:** `write_buffer_immediate`, `conditional_rendering`, `copy_texture_buffer_d24`,
  `copy_buffer_texture_bc_rgba`, `clear_render_target_view_extreme_values`, `deferred_clears`, `large_heap`,
  `suballocate_va_alignment`, `placed_msaa_alignment_workaround`, `query_timestamp_write_after_read`,
  `virtual_queries`, `write_watch`, `open_heap_from_address` (crash).
- **Passes with extra skips (31 of the 110).** These tests pass on M4DX only with sub-checks skipped because
  M4DX reports the feature or cap as unsupported. 4.0b3 runs the checks and fails them. Examples: ray tracing (5,
  e.g. `raytracing_embedded_subobjects`: "Should fail RTPSO creation"), buffer/texture feedback instructions (4),
  view instancing (2), mesh shader creation, wave size and SM 6.7 helper-lane wave ops, 64-bit atomics,
  `sdk_configuration*` (3), `large_heap`, `large_buffer_descriptors`, `viewport_index_robustness_*`, plus the four
  shader tests named above.

### Where D3DMetal 4.0b3 beats M4DX (9 tests, 6 natively passing)

| test | M4DX | 4.0b3 | note |
|---|---|---|---|
| `typed_buffers_many_objects_{dxbc,dxil}` | timeout (rerun too) | pass | known: passes with opt-in `M4DX_TYPED_BOUNDS=1` |
| `sampler_rounding` | fail (25 of 4160 checks) | **pass (all 4160)** | not a hardware limit: 4.0b3 reports `OPTIONS19.PointSamplingAddressesNeverRoundUp` (Apple samplers truncate point-sampled addresses), which the test accepts; M4DX reports it too since branch `sampler-rounding` |
| `undefined_descriptor_heap_mismatch_types` | fail | pass | known: opt-in `M4DX_TYPED_UNTYPED=1` (3.0 fails too) |
| `vs_instance_input_nonuniform_workarounds` | fail | pass | known flaky: instanced SO slot order |
| `fence_signal_ordering_raced_signal` | fail ("Expected fence_alt to be signaled") | pass | not in the known-limits list |
| `shader_instructions` | fail (`indexable_temp`, 10 checks) | pass | fails natively (1 check); 3.0 passes too |
| `null_vbv` | fail | pass | fails natively |
| `rgb9e5_rendering` | crash | pass | fails natively (1024 checks); 3.0 crashes too |

### D3DMetal 3.0 vs 4.0b3

4.0b3 gains 87 tests over 3.0 (76 natively passing). The gains: descriptor array reinterpretation and null
descriptors (12), ray-tracing validation (12), MSAA resolve and depth/stencil MSAA on every queue (9; 3.0 times out),
VRS (6), sampler feedback (5; 3.0 crashes), viewports, conservative rasterization, `execute_indirect`, mapping, and
fewer refcount leaks. It loses 8: `misaligned_root_desc_{dxbc,dxil}`, `large_buffer_descriptors`, `large_heap`,
`stencil_load`, `vtable_origins`, `sm68_wave_size_range` and `clear_unordered_access_view_buffer` (the last fails
natively).

### Per-test lists

Tags: `native fail/crash` = the test doesn't pass natively either; `skips` = the passing arm skipped more checks
than native; the last tag is the other arm's result. M vs G3 (200 / 7) and G4 vs G3 (87) differ mostly in the same
tests as above; the CSVs have them all.

#### M passes, G4 does not

- **device/queue/fence** (17): `cpu_signal_fence` (fail), `device_removed_reason` (fail), `enumerate_meta_commands` (fail), `fence_ping_pong_deadlock_stress_plain` (timeout), `fence_ping_pong_deadlock_stress_shared` (timeout), `fence_signal_order_deadlock_stress_plain` (timeout), `fence_signal_order_deadlock_stress_shared` (timeout), `fence_wait_multiple` (timeout), `fence_wait_multiple_shared` (timeout), `fence_wait_robustness` (timeout), `fence_wait_robustness_shared` (crash), `object_interface` (timeout), `object_interface_null_cases` (crash), `sdk_configuration1` (skips, fail), `sdk_configuration_creation` (skips, timeout), `sdk_configuration_set_sdk_path` (skips, timeout), `vtable_origins` (skips, fail)
- **PSO/shaders** (14): `create_graphics_pipeline_state` (fail), `create_pipeline_state` (crash), `descriptor_range_validation` (fail), `dual_source_blending_dxbc` (fail), `dual_source_blending_dxil` (fail), `get_cached_blob` (fail), `integer_blending_pipeline_state` (fail), `mismatching_pso_stages` (fail), `pipeline_library` (fail), `primitive_restart` (fail), `render_target_support_validation` (crash), `shader_io_mismatch` (skips, fail), `unusual_builtin_stage_io_dxbc` (native crash, crash), `unusual_builtin_stage_io_dxil` (fail)
- **ray tracing** (9): `raytracing` (native fail, skips, fail), `raytracing_acceleration_structure_validation` (native fail, skips, fail), `raytracing_create_root_signature_from_subobject` (skips, crash), `raytracing_default_association_tiebreak` (skips, fail), `raytracing_deferred_compilation` (native fail, skips, fail), `raytracing_embedded_subobjects` (skips, fail), `raytracing_huge_dispatch` (timeout), `raytracing_reject_duplicate_objects` (skips, fail), `raytracing_root_signature_from_subobject` (skips, fail)
- **tessellation** (9): `line_tessellation_dxbc` (fail), `line_tessellation_dxil` (fail), `quad_tessellation_dxbc` (fail), `quad_tessellation_dxil` (fail), `quad_tessellation_wrong_input_count_dxbc` (native fail, fail), `quad_tessellation_wrong_input_count_dxil` (native fail, fail), `quad_tessellation_wrong_pso_topology_dxbc` (native crash, crash), `quad_tessellation_wrong_pso_topology_dxil` (native crash, crash), `tessellation_read_tesslevel` (fail)
- **shader model 6.x** (8): `denorm_behavior_dxil` (skips, fail), `fp16_rounding_behavior_legacy` (fail), `shader_sm66_64bit_atomics` (skips, fail), `shader_sm66_wave_size` (skips, fail), `sm67_helper_lane_only_wave_ops` (skips, fail), `sm67_helper_lane_wave_ops` (native fail, skips, fail), `sm68_wave_size_range` (fail), `sv_barycentric` (skips, fail)
- **tiled resources** (8): `buffer_feedback_edge_cases_dxil` (fail), `buffer_feedback_edge_cases_sm51` (fail), `buffer_feedback_instructions_dxil` (skips, fail), `buffer_feedback_instructions_sm51` (skips, fail), `texture_feedback_instructions_dxil` (skips, fail), `texture_feedback_instructions_sm51` (skips, fail), `update_tile_mappings_remap_smem` (native crash, skips, fail), `update_tile_mappings_remap_vmem` (skips, fail)
- **MSAA/resolve** (6): `coverage_export_atoc_dxbc` (fail), `coverage_export_atoc_dxil` (fail), `placed_msaa_alignment_workaround` (fail), `resolve_non_issued_query_data` (fail), `shader_get_render_target_sample_count_dxbc` (fail), `shader_get_render_target_sample_count_dxil` (fail)
- **resources/heaps** (6): `create_heap` (fail), `create_placed_resource` (fail), `large_heap` (skips, fail), `resource_retain_workaround` (fail), `stress_fallback_render_target_allocation_device` (fail), `suballocate_va_alignment` (fail)
- **buffers/upload** (5): `buffers_oob_behavior_dxbc` (fail), `buffers_oob_behavior_dxil` (fail), `buffers_oob_behavior_vectorized_byte_address` (skips, fail), `large_buffer_descriptors` (skips, fail), `write_buffer_immediate` (fail)
- **depth/stencil** (5): `depth_bias_behaviour` (crash), `depth_stencil_sampling` (fail), `stencil_export_dxbc` (skips, fail), `stencil_export_dxil` (skips, fail), `stencil_load` (fail)
- **command lists/draws** (4): `conditional_rendering` (fail), `view_instancing` (skips, fail), `viewport_index_robustness_dxbc` (skips, fail), `viewport_index_robustness_dxil` (skips, fail)
- **barriers/aliasing** (3): `aliasing_barrier` (fail), `undefined_structured_raw_alias_dxbc` (fail), `undefined_structured_raw_alias_dxil` (native fail, fail)
- **textures/samplers** (3): `map_texture_validation` (fail), `planar_video_formats` (crash), `suballocate_small_textures` (fail)
- **UAV/compute** (2): `dispatch_huge_groups` (fail), `shader_sm66_compute_derivatives` (fail)
- **clears** (2): `clear_render_target_view_extreme_values` (fail), `deferred_clears` (fail)
- **clip/cull distance** (2): `combined_clip_and_cull_distances_dxbc` (fail), `combined_clip_and_cull_distances_dxil` (fail)
- **copies** (2): `copy_buffer_texture_bc_rgba` (fail), `copy_texture_buffer_d24` (fail)
- **descriptor heaps/tables** (2): `misaligned_root_desc_dxbc` (fail), `misaligned_root_desc_dxil` (fail)
- **exclusive fullscreen** (2): `open_heap_from_address` (crash), `write_watch` (fail)
- **geometry shader** (2): `gs_topology_mismatch_dxbc` (timeout), `gs_topology_mismatch_dxil` (timeout)
- **queries** (2): `query_timestamp_write_after_read` (fail), `virtual_queries` (fail)
- **root signature** (2): `missing_bindings_root_signature` (fail), `root_signature_byte_code2` (crash)
- **shader instructions** (2): `derivative_hoisting_dxbc` (fail), `derivative_hoisting_dxil` (fail)
- **DirectStorage** (1): `dstorage_decompression` (skips, fail)
- **indirect draws/dispatch** (1): `view_instancing_indirect_state` (skips, fail)
- **mesh shaders** (1): `mesh_shader_create_pipeline` (skips, fail)
- **rasterizer ordered views** (1): `rasterizer_ordered_views_dxbc` (native fail, skips, fail)
- **render targets/blend** (1): `unused_attachments_mix_and_match` (timeout)
- **stream output** (1): `primitive_restart_list_topology_stream_output` (native fail, fail)

#### G4 passes, M does not

- **buffers/upload** (2): `typed_buffers_many_objects_dxbc` (timeout), `typed_buffers_many_objects_dxil` (timeout)
- **command lists/draws** (2): `null_vbv` (native fail, fail), `vs_instance_input_nonuniform_workarounds` (fail)
- **descriptor heaps/tables** (1): `undefined_descriptor_heap_mismatch_types` (fail)
- **device/queue/fence** (1): `fence_signal_ordering_raced_signal` (fail)
- **render targets/blend** (1): `rgb9e5_rendering` (native fail, crash)
- **shader instructions** (1): `shader_instructions` (native fail, skips, fail)
- **textures/samplers** (1): `sampler_rounding` (fail)

#### G3 passes, M does not

- **buffers/upload** (2): `typed_buffers_many_objects_dxbc` (timeout), `typed_buffers_many_objects_dxil` (timeout)
- **command lists/draws** (2): `null_vbv` (native fail, fail), `vs_instance_input_nonuniform_workarounds` (fail)
- **UAV/compute** (1): `clear_unordered_access_view_buffer` (native crash, crash)
- **device/queue/fence** (1): `fence_signal_ordering_raced_signal` (fail)
- **shader instructions** (1): `shader_instructions` (native fail, skips, fail)

#### G3 passes, G4 does not

- **descriptor heaps/tables** (2): `misaligned_root_desc_dxbc` (fail), `misaligned_root_desc_dxil` (fail)
- **UAV/compute** (1): `clear_unordered_access_view_buffer` (native crash, crash)
- **buffers/upload** (1): `large_buffer_descriptors` (fail)
- **depth/stencil** (1): `stencil_load` (fail)
- **device/queue/fence** (1): `vtable_origins` (skips, fail)
- **resources/heaps** (1): `large_heap` (fail)
- **shader model 6.x** (1): `sm68_wave_size_range` (fail)

## Caveats

- One run per arm (plus the timeout reruns). Earlier M4DX runs show a few tests that flip between runs under
  load (e.g. `vs_instance_input_nonuniform_workarounds`), so treat single-test differences as ±1-2.
- The 60 s timeout is the harness default. Some D3DMetal timeouts (fence stress, MSAA resolve on 3.0) might pass
  with a longer limit. They reproduced at 60 s, while natively each of
  those tests finishes in 0.02-2.2 s (RX 6700 XT).
- "Pass" includes tests with skipped sub-checks (see Strict pass). A backend that correctly reports a feature as
  unsupported passes where one that advertises it and gets it wrong fails. Neither is full conformance.
- D3DMetal keeps its shader cache per executable under the user cache directory (`.../C/d3dm/d3d12.exe/`). 3.0 and
  4.0b3 shared that directory; it is not known whether its entries are keyed by D3DMetal version. Before the full
  runs, each arm ran a 13-test smoke run (setup check). Cache state can change timing (and so timeouts), not
  results.
- The test binary is vkd3d-proton's own suite, written against vkd3d-proton's behaviour. Some checks (refcount
  leaks, exact validation HRESULTs) matter more to a test suite than to games.
- `fail` counts tests, not checks. A D3DMetal test that fails one check in 5,000 counts the same as a total
  failure. The CSVs have `executed`/`failures` per test.
- M4DX ran with its defaults. Opt-in switches (`M4DX_TYPED_BOUNDS`, `M4DX_TYPED_UNTYPED`, ...) would add the known
  extra passes.
