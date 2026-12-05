<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Shader-execution levers on the HZD replay (2026-12-05)

Question: how much GPU time do the shader-codegen and pipeline options M4DX picks cost on HZD? Covers the MSC
compatibility flags, the MSC code-generation target, and compute pipeline hints.
Machine: M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3. Capture `hzd3` (60 frames, wire 27), `m4dx-replay --no-images`,
GPU busy summed over frames 2-59, main 0780e80. A vkd3d suite was running on the machine during the timing rounds, so
treat the spread as an upper bound.

## Where the time goes (M4DX_PROFILE_SHADERS)

New diagnostic: `M4DX_PROFILE_SHADERS=<csv>` writes precise Metal 4 counter-heap timestamps at the start and end of every
render and compute encoder, and around every draw and dispatch. m4dx-replay reads them after each frame and writes one CSV row
per interval (frame, kind, VS/CS hash, PS hash, draws, ns). Limits found along the way: a timestamp heap holds at most
4096 entries, and a process gets ~32 heaps (the profiler takes up to 16). On this TBDR GPU, per-draw timestamps inside a
render pass aren't meaningful (sub-µs medians, sums larger than the frame). Encoder intervals are plausible for 1-draw
passes. Some samples are stale (hundreds of ms); drop anything over 5 ms.

Frame: ~6.4 ms GPU busy. The heaviest identifiable items per frame:
- deferred sun light `b5b3e24d`: 130 µs.
- `49ecf11b` lighting: 114 µs.
- `5cc5517b`: 170 µs per draw, but it doesn't run every frame.
- `92831b78`, `64e4fdd4`, `7c36e54f`, `30f42dfa`: 50-60 µs each.
- compute dispatches: 1.4 ms in total, the largest `feb62656` (36 dispatches, 0.35 ms).
- shadow-map passes (`b0933a79`, ~100 draws per frame): can't be split per draw.

No single shader is more than ~2-3 % of the frame.

## Levers (8 interleaved rounds, sum over frames of the per-frame minimum across rounds; noise ±1 %)

| variant | GPU vs main | images |
|---|---|---|
| same code, knobs built in, off (noise check) | -0.4 % | identical |
| MSC flags without boundsCheck (524) | -1.0 % | identical |
| without textureMinLODClamp (521) | -0.4 % | identical |
| without samplerLODBias (517) | n/a | **2.6 % of pixels wrong** in frames 58-59 (HZD uses sampler LOD bias) |
| without disableNanInfOptimization (13) | -0.7 % | identical |
| no flags (0) | n/a | wrong (LOD bias) |
| IRCompilerSetMinimumGPUFamily Apple7 / 8 / 9 / 10 | +1.0 / +0.5 / -0.6 / 0.0 % | identical; metallibs byte-identical to Metal3 for 208/208 sampled HZD shaders, so this is noise |
| IRCompilerSetMinimumDeploymentTarget macOS 26.0 | -0.6 % | identical |
| compute pipelines with maxTotalThreadsPerThreadgroup = numthreads, threadGroupSizeIsMultipleOfThreadExecutionWidth | -0.5 % | identical |
| all DXIL rewrites off (`M4DX_DXIL_REWRITE=0`), image run only | not timed | identical |

**Conclusion:** none of these levers gets past the noise. boundsCheck (−1 %) and dropping the NaN/Inf optimisation
switch (−0.7 %) come closest, and both change D3D12 semantics. They stay opt-in through `M4DX_MSC_FLAGS`, which already
exists. The AIR-level −8 % from `msc_flags_hzd.md` doesn't show up as GPU time on the M5 Max.

What boundsCheck guards in HZD's lighting PS (`b5b3e24d`): every constant-buffer read from a descriptor-table CBV becomes
`select(size > offset, ptr, null)`, compared against the CBV size in the descriptor entry. D3D12 lets a CBV view be
smaller than the declared cbuffer (reads past it return 0). So a shader can't be proven safe at compile time: dropping
the check would need a draw-time variant keyed on the bound CBV sizes. At ≤1 %, it isn't worth it.

A run without boundsCheck and without the NaN switch (`M4DX_MSC_FLAGS=12`) never finished: the process hung on exit,
and the machine was overloaded at the time, so the cause isn't established.
