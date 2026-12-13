<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# HZD toward 60 fps stereo reproject on Apple8: where the frame goes, and what M4DX can still take (2026-12-13)

Target: HZD `M4DX_STEREO=reproject` at 60 fps on the M2 Pro (Apple8, 16-core GPU), i.e. a ~16.7 ms mono frame at
1920x1200 per eye. Today (run-20261213-215436, main e51080b, macOS 27.2.1): P 43.1 fps, HUD GPU 23.79 ms; D3DMetal 3
40.4 fps / 24.68 ms. The gap to the target is ~7 ms (~30 %).

Machines: Apple8 numbers come from the M2 Pro 16-core GPU (macOS 27.0.1/27.2.1, CrossOver 26.3), either from the
12-12 Metal System Traces (research/gpu_overlap.md, dumps in `opt/x-overlap-runs`, main 1e26e8b, 1814x1178) or from
the 12-13 live M4DX_STATS logs. Replay and bench numbers: M5 Max 40-core GPU, macOS 27.2.1 (26B131), AC power,
shared with another agent (clock moved between 1240 and 1620 MHz in replay rounds).

## 1. The Apple8 frame (mono, M4DX, traced, per frame, medians of 202 frames)

| | ms |
|---|---|
| frame period / GPU busy (union) | 21.36 / 20.62 (96.5 % busy: GPU-bound) |
| channel time: fragment / vertex / compute | 13.58 / 4.66 / 4.49 (sum 22.7; 2.1 ms hidden by overlap) |
| encoders | 157 render + 50 compute |

`M4DX_STATS` `gpu busy` (17.1-19.0 ms/frame in the 12-13 logs) is a lower bound: commits whose feedback has no GPU
start are skipped (stats.rs `gpu_span`). The trace says the GPU is ~96 % busy; the clock log says 100 % active at
1392 MHz. So the frame is GPU work, not latency.

By category (positions from the trace, identified with research/hzd_encoders.md and the hzd4 passlog):
- **Full-resolution full-screen lighting/post passes, ~7.5 ms fragment** (28 passes; 1-draw). Top two: deferred
  lighting `49ecf11b` 1.41 ms and `30f42dfa` 1.05 ms; then G-buffer resolve/AO/post 0.2-0.6 ms each. M4DX's are at
  or below D3DMetal 3's (pos 35: M 1412 vs D 1497 µs).
- **Compute, 4.5 ms** (frame start 0.65 + 0.51 ms blocks, culling/particles); D3DMetal 4.7.
- **Vertex, 4.7 ms**: G-buffer, shadow cascades (2x 2048², 1024², V 170-260 µs each), reduced-res chains.
- **Reduced-res chains (bloom/mip chains, 1-draw tiny passes), ~3.8 ms**, of which the tail's ~50 tiny passes cost
  10-30 µs each, mostly fixed.
- **Stereo reproject (P only): 1.35 ms present command buffer + 0.23 ms snapshot copies per frame** (live stats
  `stereo_present_gpu` 117 ms / 87 presents; `stereo_snap_gpu` 20 ms). Same as sfstereo's composite under D3DMetal
  (1.34 ms fragment, hzd_encoders.md). On the M5 Max it is 0.35 ms (stereo.md), so it scales like the frame (~5.7 %).
  Its visible cost in fps is smaller (P vs M: 43.1 vs 43.2 fps here, -1.2 % and +0.47 ms HUD in hz3d) because the
  present queue overlaps the next frame, but on a saturated GPU it is not free.

Translation-layer structure is at parity with D3DMetal (x-hzd, x-overlap): passes, encoders, barriers, load/store,
compression. Neither HZD's shaders nor its formats give M4DX anything big that it adds: HZD's DXIL is pure fp32 (no
min16float in any of the 431 dumped shaders), no half-precision lever.

## 2. Ranked levers (Apple8 ms per frame, P arm)

| # | lever | evidence | est. Apple8 | kind |
|---|---|---|---|---|
| 1 | **In-game FSR** (graphicsconfig.ini `UpscaleMethod = Off` today) | ~65 % of the frame scales with pixels (F 13.6 + part of C); Quality = 0.44x pixels | **-7..-9 ms** (Quality), -5..-6 (UltraQuality) | game setting, not M4DX; the only lever that reaches 60 |
| 2 | Barrier precision (resource-scoped waits instead of queue-wide barriers) | M5 hzd4 ceiling `BARRIERS=none` -20 %, needed-only -15 % (barrier_ceiling.md); Apple8 traces say overlap mostly stretches (slope ~0) | unknown, 0..1 ms | weeks; needs an Apple8 *offscreen replay* ceiling first |
| 3 | Reproject compose cheaper (`M4DX_STEREO_STEPS`, half-res march, left-eye copy) | 1.35 ms GPU on Apple8; right eye = 17-step march + 7 bisection samples per pixel | -0.3..-0.7 (visible ≤0.5) | image trade (Gioele's tuned algorithm); `STEPS=8` is an env arm today |
| 4 | `M4DX_MSC_FLAGS=520` (no BoundsCheck/MinLODClamp) | -1.4 % replay GPU (msc_flags_timed.md) | -0.25..-0.35 | robustness trade, Matteo's call |
| 5 | RTC feedback targets (rule extension, runtime-affine) | rtc_feedback.md / x-hzd: 3 G-buffer targets | -0.1..-0.25 | 1 day, image risk |
| 6 | `M4DX_NATIVE_LOD_BIAS=1` (new, below) | drops MSC's per-sample bias emulation; -0.5..-0.8 % replay in msc_flags_timed (517) | -0.1..-0.2 | **not exact on HZD** (below) |
| 7 | Depth-only passes without their dead PS (HZD shadows draw with a PS that writes SV_Target0 = 1 and no RT) | `bench/depthnops.m` on the M5 Max: ps vs no fragment function -0.4 %, +1.6 %: **the driver already drops it** | 0 | rejected |
| 8 | Framebuffer fetch for the in-place lighting read (MSC `IRCompilerSetFramebufferFetchResourceSpace`) | `64e4fdd4` reads its own target at a 2x2 neighbourhood (bilateral upsample), not own-pixel | 0 | rejected |

Sum of the M4DX-side items that are cheap to try (3, 4, 5, 6): ~0.7-1.3 ms, i.e. 43 -> ~45 fps. 60 fps at 1920x1200
per eye on the M2 Pro needs the game rendering fewer pixels (FSR) or a lighter preset; nothing in the translation
layer is close to 7 ms.

## 3. `M4DX_NATIVE_LOD_BIAS=1` (opt-in)

macOS 26 added `MTLSamplerDescriptor.lodBias` (S4.6, [-16, 15.999], D3D12's range). With the switch, D3D12's
MipLODBias goes into the Metal sampler state (heap and static samplers) and the shaders are compiled without MSC's
`SamplerLODBias` emulation (both switch together, also under an explicit `M4DX_MSC_FLAGS`; the shader caches key on
the flags).

`tests/lodbias` (compute; mips with distinct values, so the trilinear result gives the LOD used; M5 Max):

| op, sampler bias b | D3D12 rule | MSC emulation (default) | Metal sampler lodBias |
|---|---|---|---|
| SampleLevel(L) | L + b (vkd3d test_sample_instructions rows 29-33) | L + b | L + b |
| SampleGrad | grad LOD + b | **grad LOD (bias dropped)** | grad LOD + b |
| SampleCmpLevelZero, b = +2 | unclear (0, or 0 + b if it is SampleCmpLevel(0)) | mip 0 | mip 2 |

So MSC 4.0b3's emulation drops the bias on SampleGrad (a correctness bug of the default; HZD's dumped shaders use no
SampleGrad), and Metal's sampler bias also biases `level(0)`.

On the hzd4 replay the switch changes **3.3 % of pixels** (max 99/255), all on foliage and ground textures; there the
image is slightly softer (mean horizontal gradient -6 %). HZD uses no SampleGrad and one SampleCmpLevelZero shader,
so the difference comes from implicit-LOD `Sample` through biased (likely anisotropic) samplers: Metal applies a
sampler-state bias and a shader `bias()` differently under anisotropic filtering. Which one matches D3D12 hardware is
not established. GPU time: inside the replay's noise today (clock 1240-1620 MHz between rounds; Mcycles per arm
overlap). **Not proposed as a default**; kept for the Apple8 live A/B (texture-bound fragment work may show it) and
because it is the D3D12-correct path for SampleGrad.

## 4. What needs the M2 Pro

- Live, untraced, reproject: P (defaults) vs PL (`M4DX_NATIVE_LOD_BIAS=1`) vs PF (`M4DX_MSC_FLAGS=520`) vs PS
  (`M4DX_STEREO_STEPS=8`), with D as reference.
- Optional, offscreen only (no live sync-removing arms on the M2 Pro): the hzd4 replay with `M4DX_BARRIERS=none` vs
  defaults on Apple8, to price lever 2 before anyone builds it.
- Game-setting probe (not M4DX): P with `UpscaleMethod = FSR`, `UpscaleQuality = Quality` / `UltraQuality`.
