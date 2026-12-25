# Typed-buffer UAVs that a shader only reads (`M4DX_UAV_READS`, opt-in)

**The cost.** MSC 4.0 beta 3 puts a texture fence (`air.fence_texture_buffer_1d`) before every read of a typed-buffer UAV, also in shaders that
write no UAV. Such a fence only orders the shader's reads after its own writes, so without a write it orders nothing. In HZD the M2 Pro session
found two pixel shaders and eight vertex shaders with such fences. One of the pixel shaders took 501 us with them and about 320 us without.

**The change.** With `M4DX_UAV_READS=1` the DXIL pass `uavReads()` (`tools/dxilconv/dxilconv-unix.patch`) turns those UAVs into SRVs before MSC sees
them. MSC emits no fence for an SRV.
- A root signature declares the UAV as a UAV, so `uav_read_ranges()` (`pipeline.rs`) repeats every UAV range of a descriptor table as an SRV range
  at the same offset, in register space + `UAV_READS_SPACE`. The rewritten shader finds the same descriptor through it. This is the mechanism the
  custom-border rewrite uses.
- The pass runs before the typed pad, so a view that starts at an unaligned element gets its offset as before.
- What the shader does with UAVs is still taken from the game's own bytecode (`RootSig::uav_use`), so barriers and waits don't change.
- The rewrite flags are part of the converter cache key, so shaders made with and without the switch are never mixed.

**When a shader is left alone.** The whole shader, on any of these:
- a UAV store, atomic, counter update or sampler feedback write, or a call the pass can't see into;
- a UAV that is rasterizer ordered, globally coherent or has a counter;
- a library (ray tracing) shader, or a pipeline without a root signature.

Reads of typed *texture* UAVs keep their fence.

## Checked

Offline, on 23 small shaders (SM 6.0 and 6.6): only shaders that read such a UAV and write none change, and with the switch off the output is
byte-identical to the installed library. Fences after MSC, before -> after: `ps_read` 3 -> 0, `ps_heap` 2 -> 0, `ps_rawread` 1 -> 0, `vs_read`
1 -> 0, `ps_texread` 2 -> 1 (the texture read). `ps_array` and `ps_coherent` don't convert in that setup, with or without the pass, because it has no
root signature.

`uavreadtest` draws with a vertex and a pixel shader that read such UAVs, after a compute shader wrote the buffer. It covers views that start at
unaligned elements, an unbounded array indexed non-uniformly, appended ranges, GetDimensions and reads past the end. `tools/run-tests.sh` runs
it with the switch off and on.

Results with the switch on (M5 Max 40-core GPU, macOS 27.2.1, 2026-12-25):
- `uavreadtest` passes with the switch off and on. The converter reports the rewrite for its vertex and pixel shader and not for its compute shader.
- vkd3d suite: 560 pass / 30 fail / 4 crash / 5 timeout of 599. Against main without the switch only two `test_sdk_configuration*` tests differ. They
  timed out, also time out now and then without it, and pass when run alone.

**Missing before it can be a default:** pictures in games, the gain in HZD on the M2 Pro, and an HZD popcheck.
