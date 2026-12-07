<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# HZD popping: depth pre-pass + EQUAL without position invariance (2026-12-07)

Symptom: in Horizon Zero Dawn under M4DX, mainly on the M2 Pro, rocks, cliffs, terrain slopes and structures pop
on and off. The canyon wall drops out, the arch changes silhouette, and the scaffolding tower shows screen-door
holes and pale pieces, even with a static camera. D3DMetal 3.0 is clean. research/m2pro_live_2026-12-07.md has
the canyon-wall rate: 3 of 5 runs on M4DX, 0 of 3 on D3DMetal.

Machines: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3** (replay, analysis); M2 Pro 16-core GPU (Apple8),
macOS 27.0.1, CrossOver 26.3 (live clips, Apple8 replay).

## Short answer

- **What HZD does.** It draws its big occluders twice per frame:
  - first in a depth pre-pass (D32S8, depth write, LESS / LESS_EQUAL) with one vertex shader;
  - then with `D3D12_COMPARISON_FUNC_EQUAL` and no depth write, with a *different* vertex shader.
  - The two shaders compute SV_Position with the same FMad chain, and every op is tagged `!dx.precise` (HLSL
    `precise`). On D3D12 that makes the two positions bit-identical, so the EQUAL test passes.
- **What M4DX did.** It converted without MSC's `IRCompatibilityFlagPositionInvariance`. Metal may then compile the
  two position chains differently: FMA contraction and scheduling differ per shader and per GPU family.
  - Where the two results differ by an ulp, EQUAL fails and the pixel is lost.
  - TAA jitter changes the rounding every frame. Stippled holes therefore move from frame to frame, and TAA turns
    them pale. Where the mismatch is systematic, whole objects vanish.
- **Fix: `M4DX_POSITION_INVARIANCE=1`** (opt-in for now) adds the flag. MSC then emits invariant positions.

## What HZD draws (hzd4 capture, frame 30)

| depth state (enable, write, func, DSV) | draws | indices |
|---|---|---|
| 1, 1, LESS_EQUAL, D32 (G-buffer etc.) | 896 | 3.16 M |
| 1, 1, LESS, D32S8 (pre-pass) | 127 | 1.21 M |
| 1, 1, LESS_EQUAL, D32S8 (pre-pass) | 112 | 1.99 M |
| **1, 0, EQUAL, D32S8** | **111** | **0.91 M** |
| others | 42 | 0.10 M |

- All 69 meshes drawn with EQUAL (index buffer, count, start, base vertex) are also drawn in the D32S8 pre-pass.
- Every pair uses two different vertex shaders. Examples (md5 of the DXIL): fc5a558e → 181c177c (14 meshes),
  4d3ca240 → c7100909 (8), fc5a558e → 68519cba (5).
- `dxc -dumpbin` of fc5a558e and 181c177c shows the SV_Position chain as `fmul` plus three `FMad`, then the
  view-projection `FMad` chain, each with `!dx.precise`.

`metal-shaderconverter --positionInvariance` changes the output of both shaders: 20116 → 21412 and
23848 → 25160 bytes.

## Results

M5 Max replay (hzd4, 60 frames, image runs):

| arm | vs defaults |
|---|---|
| `M4DX_POSITION_INVARIANCE=1` (same as `M4DX_MSC_FLAGS=541`) | worst frame 0.0086 % of pixels; run-to-run noise is 0.006 % |
| `M4DX_DEPTH_EQUAL_AS_LE=1` (diagnostic) | 4.6 %, all in grass |

- On the M5 Max the two vertex shaders already agree, so the flag changes nothing visible. That fits "clean on the
  M5 Max".
- EQUAL-as-LE is not a clean reference: HZD also uses EQUAL to select between grass layers.

Cost (M5 Max, hzd4 replay, `--no-images`, ABBA 8 rounds, `M4DX_STATS_GPUFREQ=1`, no vkd3d running; GPU busy
ms/frame, median of frames 5–59):

| arm | per round | median | clock |
|---|---|---|---|
| defaults | 4.916 4.934 4.906 4.896 4.893 4.897 4.894 4.899 | 4.898 | 1600–1606 MHz |
| `M4DX_POSITION_INVARIANCE=1` | 4.885 4.875 4.865 4.917 4.871 4.853 4.874 4.865 | 4.873 (**−0.5 %**) | 1562–1607 MHz |

Per-round deltas run from −1.2 % to +0.4 %; the +0.4 % round ran at 1562 MHz. That is no cost on this GPU.

Tests with the flag on (bottle m4dx-test-a1):
- `tools/run-tests.sh`: 52 PASS, 0 FAIL.
- Full vkd3d-proton: 562 pass vs 561 in `pm/m166-off.csv`. The only differences are the known flakes:
  `test_sdk_configuration*` and `test_root_signature_embedded` (crash → timeout).

Live HZD on the M5 Max with the flag: the cold shader compile reached gameplay 28 s after Continue, with 0 MSC
errors, 118 fps (V-sync) and 5.0 GPU ms/frame.

M2 Pro (Apple8) live canyon A/B, defaults vs flag: PENDING.

## What it is not (ruled out on the way)

- **GPU readback races.** HZD reads back 13 buffers per frame:
  - q2 async-compute culling lists (count + IDs);
  - q0 frame-start culling results, 87 KB to 1.3 MB;
  - mips 2–5 of the R32F 160x100 depth pyramid.

  A replay diagnostic (`M4DX_REPLAY_DUMP_T2B`, branch `popping-diag`) dumps them at every Present. They are
  identical across runs and with `M4DX_BARRIERS=always`, apart from the order of atomic-append lists. HZD
  fence-waits (infinite timeout) right after each submit whose results it needs.
- **Cross-queue overlap.** No q2 dispatch reads anything that q0's dispatches, render targets or vertex-side UAV
  writes produce, or that copies on any queue produce, in the same frame or the previous one. This uses the
  resolved bindings and a thread-attributed passlog.
- **ExecuteIndirect, predication, occlusion queries.** HZD uses none in these captures.
- **Readback heaps.** They are plain shared `MTLBuffer`s mapped directly, so the CPU sees exactly what the GPU
  wrote.

## Using it

- `M4DX_POSITION_INVARIANCE=1`: sets `IRCompatibilityFlagPositionInvariance` on every MSC compile.
  - Shader-cache keys change with it, so the first run compiles cold.
  - Unset: the same flags and cache keys as before.
- `M4DX_DEPTH_EQUAL_AS_LE=1` (diagnostic only): runs EQUAL depth tests as LESS_EQUAL.

Before making the flag the default: a canyon popcheck on the M2 Pro (defaults vs flag) and a GPU-cost A/B.
Invariance restricts vertex-shader scheduling.
