<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Classic Metal vs Metal 4 on Apple8: per-draw binding and residency

**Question.** Does per-draw resource binding and residency cost more GPU time on Apple8 with Metal 4 than with
classic Metal? This is one of the m3vm4 microbenchmarks. They look for the MTL4 API path behind the ~22 % extra GPU
work that both Metal 4 stacks (M4DX and D3DMetal 4.0b3) do per HZD frame on the M2 Pro compared with D3DMetal 3.0
(research/msc3_vs_msc4.md).

**Answer: no.** On the M2 Pro, every Metal 4 binding method costs the same GPU time as its classic counterpart, within
±1.5 %. That holds for M4DX's exact per-draw pattern against D3DMetal-3.0-like useHeap/useResource/residency-set
binding. Residency-set size makes no measurable difference either, from 2 to 50,002 allocations and from 35 MB to
4.1 GB. The only classic API that is cheaper is `setVertexBytes`/`setFragmentBytes` for MSC's top-level argument
buffer, by 1.1 ns per draw on the M2 Pro. It saves more on the M5 Max (1.8 ns), so it is not an Apple8 effect, and at
HZD's ~2,400 draws it is worth ~3 µs per frame. **Binding and residency are ruled out as the source of the Apple8
gap.**

Machines:
- M2 Pro 16-core GPU (Apple8), 32 GB, macOS 27.0.1. All rounds ran at the top clock, 1398 MHz.
- M5 Max 40-core GPU, macOS 27.2.1 (control). All rounds ran at 1620 MHz.

Same binary on both, built on the M5 Max (arm64).

## Method

Tool: `bench/bindbench.m` (build line in its header). Raw data: `bench/results/m2pro-2026-12-07-bindbench.csv` and
`bench/results/m5max-2026-12-07-bindbench.csv`. These files hold `row` lines (one per batch), `sum` lines (per arm) and
`pair` lines (per classic/MTL4 pair).

**Workload.**
- N = 2,000, 5,000 and 20,000 draws per render pass onto a 1920×1080 RGBA8 target (Clear/Store).
- Each draw is a 16×16 px quad (two triangles, 6 vertices) from a vertex buffer at slot 6 with a dynamic stride, as
  M4DX binds VBs.
- Each draw has its own 48-byte constants (256-byte stride, the D3D12 CBV alignment) and samples one of 64 64×64
  textures. Draw i uses texture 7i mod 64 and cell i mod 8040, so N = 20,000 overdraws about 2.5×.
- The resources (target included) sit in one private, untracked `MTLHeap`. Upload-ring data goes to one shared buffer.
- Both APIs use the same classic-made `MTLRenderPipelineState`s, as M4DX does.

**Arms.** `c-` arms use `MTLCommandQueue` + `MTLRenderCommandEncoder`; `m-` arms use `MTL4CommandQueue` +
`MTL4RenderCommandEncoder` + `MTL4ArgumentTable`.

| arm | per draw | residency |
|---|---|---|
| `*-inst` | 1 draw of N instances (data and texture picked by `instance_id`): the floor | c: `useHeap` once; m: queue residency set |
| `*-once`, `*-once-idx` | N draws, nothing rebound (`baseInstance` picks data/texture); `drawPrimitives` / `drawIndexedPrimitives` | same |
| `c-buf` / `m-buf` | constants rebound: `setVertexBuffer`+`setFragmentBuffer` with an offset / table `setAddress` (table bound once) | same |
| `m-buf-rebind` | `m-buf` + `setArgumentTable` per draw | set |
| `c-tex` / `m-tex` | texture rebound: `setFragmentTexture` / table `setTexture(gpuResourceID)` | none needed / set |
| `*-buftex`, `m-buftex-rebind` | both of the above (+ `setArgumentTable` per draw) | same |
| `c-bytes` / `m-ring` | constants via `setVertexBytes`+`setFragmentBytes` / memcpy into an upload ring + `setAddress` | `useHeap` / set |
| **`m-msc`** | **M4DX's `prepare_draw` with default flags** (src/unix/src/queue.rs): per draw `setAddress:attributeStride` for the VB, `setAddress` for slots 0/1 (descriptor and sampler heaps), root signature memcpy'd into the ring and `setAddress` at slots 2 and 3, then `setArgumentTable(V\|F)` | one queue residency set (heap + ring) |
| `m-msc-diet` | `M4DX_BIND_DIET=1`: only slots 2/3 rewritten per draw, table bound once | same |
| **`c-msc-heap`** | **closest classic equivalent (D3DMetal-3.0-like)**: the same root signature in the ring, bound with `setVertexBuffer`/`setFragmentBuffer` offset at 2; heaps at 0/1 and VB bound once | `useHeap` once per encoder |
| `c-msc-use` | same | `useResources` for the 3 buffers once + `useResource(texture, Read, Fragment)` per draw |
| `c-msc-useall` | same | `useResources` (64 textures + 3 buffers) once per encoder |
| `c-msc-bytes` | root signature via `setVertexBytes`/`setFragmentBytes` | `useHeap` once |
| `c-msc-rs` | as `c-msc-heap` | the same residency set added to the classic queue; no `use*` calls |

The MSC-pattern shaders read the root signature at `buffer(2)`. It holds pointers to a descriptor-table entry, a
sampler-heap entry and the CBV. The descriptor-table entry is a 24-byte `IRDescriptorTableEntry` carrying the
texture's `gpuResourceID`. The sampler-heap entry carries the sampler's `gpuResourceID` (a sampler made with
`supportArgumentBuffers`). These are hand-written equivalents of MSC's top-level argument buffer, not MSC output.
Not tested: `MTL4ArgumentTable setResource:atBufferIndex:`. It takes an `MTLResourceID`, which buffers don't have, so
it is for acceleration structures and function tables. Neither M4DX nor a D3D12 draw path would use it.

**Residency sweep (phase `rs`).** The residency set (on the MTL4 queue and on `c-msc-rs`'s classic queue) holds the
heap and the ring, plus one of these:
- 1,000 × 16 KB buffers;
- 50,000 × 16 KB buffers;
- 1,000 × 4 MB buffers (4 GB);
- 4 × 1 GB buffers.

Each set is committed with `requestResidency`. Arms: `m-msc`, `m-msc-diet`, `m-once`, `c-msc-rs`, and `c-msc-heap`
(no set, control).

**Correctness.** Before any timing at each N and residency set, every arm renders once and the target is read back.
The checks:
- every arm's image must hash the same;
- the covered-pixel count must be exactly min(N, 8040) × 256;
- one pixel of the last draw must match a CPU reference (±1).

All 23 arms gave identical images at every N, on both machines, with the same hashes on both GPUs (e.g. N = 20,000:
`50d8fc18401cd57f`). The check does catch errors: a stride bug in the first build changed coverage in 6 arms and
was caught.

**Timing.**
- Each GPU sample is one command buffer:
  - classic: `MTLCommandBuffer` `GPUStartTime`/`GPUEndTime`;
  - MTL4: `MTL4CommitFeedback` `GPUStartTime`/`GPUEndTime`.
- A batch is K = 5 samples of one arm, all encoded first (CPU encode time measured begin-to-`endEncoding`), then
  committed back to back.
- Each sample follows an ALU heater on the same queue. The heater is calibrated hot to ≥1 ms and sized to cover the
  CPU's encode time of the next batch. Heater and sample are serialised with an `MTLSharedEvent`, so they never
  overlap.
- Every batch is chained to the previous one through that event, including across the classic and MTL4 queues. The
  CPU encodes batch j+1 while batch j runs, so the GPU never idles and the clock stays at the top.
- 9 rounds; each round runs every arm once, and the order is reversed every other round (ABBA). A 1 s warm-up runs
  before each series.
- The GPU clock comes from IOReport (`bench/gpufreq.h`), sampled in the completion handler of each batch's last
  sample. Mcycles = µs × MHz / 10⁶.
- Per arm: median over rounds of the per-batch median. Pair ratio (MTL4 / classic Mcycles): median of the per-round
  ratios. A round is dropped from a pair when the two arms' clocks differ by >10 %; none were dropped in the runs
  reported here.
- A first run (r1, not used) committed each sample as soon as it was encoded and calibrated the heater cold. On the
  M5 Max this left idle gaps, and round 0 ran at 390–550 MHz with bimodal sample times. The method above fixes that.
  The M2 Pro's r1 per-arm times agree with r2 within ±5 %, and the pair ratios are the same.

## Results

### GPU time per render pass, base residency set (2 allocations)

µs = median GPU time of the pass; Mcyc = µs × MHz / 10⁶; ratio = MTL4 / classic Mcycles (median of per-round ratios;
>1 means MTL4 costs more). M2 Pro at 1398 MHz, M5 Max at 1620 MHz in every round.

**N = 20,000 draws**

| classic vs MTL4 | M2 Pro c µs | M2 Pro m µs | M2 Pro c Mcyc | M2 Pro m Mcyc | **M2 Pro ratio** | M5 Max c µs | M5 Max m µs | M5 Max c Mcyc | M5 Max m Mcyc | **M5 Max ratio** |
|---|---|---|---|---|---|---|---|---|---|---|
| `c-inst` vs `m-inst` | 158.4 | 158.5 | 0.221 | 0.222 | **1.001** | 54.4 | 54.4 | 0.088 | 0.088 | **1.001** |
| `c-once` vs `m-once` | 314.0 | 312.8 | 0.439 | 0.437 | **1.007** | 140.9 | 141.0 | 0.228 | 0.229 | **0.999** |
| `c-once-idx` vs `m-once-idx` | 332.7 | 331.4 | 0.465 | 0.463 | **0.995** | 150.6 | 150.5 | 0.244 | 0.244 | **1.000** |
| `c-buf` vs `m-buf` | 390.5 | 389.0 | 0.546 | 0.544 | **0.997** | 206.8 | 203.3 | 0.335 | 0.329 | **1.000** |
| `c-buf` vs `m-buf-rebind` | 390.5 | 391.7 | 0.546 | 0.545 | **1.004** | 206.8 | 203.8 | 0.335 | 0.330 | **0.983** |
| `c-tex` vs `m-tex` | 396.9 | 398.0 | 0.555 | 0.556 | **1.002** | 212.9 | 206.1 | 0.345 | 0.334 | **0.983** |
| `c-buftex` vs `m-buftex` | 389.4 | 389.4 | 0.544 | 0.544 | **0.999** | 208.1 | 205.6 | 0.337 | 0.333 | **1.006** |
| `c-buftex` vs `m-buftex-rebind` | 389.4 | 388.4 | 0.544 | 0.543 | **0.998** | 208.1 | 205.1 | 0.337 | 0.332 | **0.977** |
| `c-bytes` vs `m-ring` | 389.6 | 389.2 | 0.545 | 0.544 | **1.001** | 208.3 | 213.5 | 0.337 | 0.346 | **1.028** |
| **`c-msc-heap` vs `m-msc`** | 435.8 | 436.5 | 0.609 | 0.610 | **1.002** | 235.1 | 235.5 | 0.381 | 0.382 | **1.002** |
| `c-msc-use` vs `m-msc` | 440.9 | 436.5 | 0.616 | 0.610 | **0.986** | 235.0 | 235.5 | 0.381 | 0.382 | **1.004** |
| `c-msc-useall` vs `m-msc` | 439.7 | 436.5 | 0.615 | 0.610 | **0.993** | 235.0 | 235.5 | 0.381 | 0.382 | **1.000** |
| `c-msc-bytes` vs `m-msc` | 413.8 | 436.5 | 0.578 | 0.610 | **1.051** | 199.4 | 235.5 | 0.323 | 0.382 | **1.183** |
| `c-msc-rs` vs `m-msc` | 443.0 | 436.5 | 0.619 | 0.610 | **0.986** | 234.8 | 235.5 | 0.380 | 0.382 | **1.001** |
| `c-msc-heap` vs `m-msc-diet` | 435.8 | 433.7 | 0.609 | 0.606 | **0.998** | 235.1 | 235.4 | 0.381 | 0.381 | **0.996** |
| `c-msc-rs` vs `m-msc-diet` | 443.0 | 433.7 | 0.619 | 0.606 | **0.989** | 234.8 | 235.4 | 0.380 | 0.381 | **0.997** |

**N = 2,000 draws** (HZD-like count)

| classic vs MTL4 | M2 Pro c µs | M2 Pro m µs | M2 Pro c Mcyc | M2 Pro m Mcyc | **M2 Pro ratio** | M5 Max c µs | M5 Max m µs | M5 Max c Mcyc | M5 Max m Mcyc | **M5 Max ratio** |
|---|---|---|---|---|---|---|---|---|---|---|
| `c-inst` vs `m-inst` | 52.0 | 52.2 | 0.073 | 0.073 | **1.005** | 29.0 | 28.9 | 0.047 | 0.047 | **1.000** |
| `c-once` vs `m-once` | 68.0 | 67.1 | 0.095 | 0.094 | **0.985** | 43.7 | 43.7 | 0.071 | 0.071 | **1.002** |
| `c-once-idx` vs `m-once-idx` | 68.2 | 68.3 | 0.095 | 0.096 | **1.002** | 45.5 | 45.5 | 0.074 | 0.074 | **1.001** |
| `c-buf` vs `m-buf` | 78.3 | 75.5 | 0.110 | 0.105 | **1.003** | 68.6 | 68.8 | 0.111 | 0.112 | **1.002** |
| `c-buf` vs `m-buf-rebind` | 78.3 | 75.3 | 0.110 | 0.105 | **0.998** | 68.6 | 68.7 | 0.111 | 0.111 | **1.002** |
| `c-tex` vs `m-tex` | 78.4 | 76.4 | 0.110 | 0.107 | **0.998** | 69.6 | 69.7 | 0.113 | 0.113 | **1.000** |
| `c-buftex` vs `m-buftex` | 77.4 | 76.1 | 0.108 | 0.106 | **1.003** | 68.5 | 68.4 | 0.111 | 0.111 | **1.002** |
| `c-buftex` vs `m-buftex-rebind` | 77.4 | 76.8 | 0.108 | 0.107 | **0.996** | 68.5 | 68.4 | 0.111 | 0.111 | **1.002** |
| `c-bytes` vs `m-ring` | 77.5 | 76.1 | 0.108 | 0.106 | **0.989** | 68.7 | 68.9 | 0.111 | 0.112 | **1.001** |
| **`c-msc-heap` vs `m-msc`** | 79.9 | 83.0 | 0.112 | 0.116 | **1.000** | 76.2 | 75.4 | 0.123 | 0.122 | **0.992** |
| `c-msc-use` vs `m-msc` | 82.4 | 83.0 | 0.115 | 0.116 | **0.979** | 75.5 | 75.4 | 0.122 | 0.122 | **1.003** |
| `c-msc-useall` vs `m-msc` | 82.1 | 83.0 | 0.115 | 0.116 | **0.990** | 74.7 | 75.4 | 0.121 | 0.122 | **1.002** |
| `c-msc-bytes` vs `m-msc` | 80.2 | 83.0 | 0.112 | 0.116 | **1.026** | 70.9 | 75.4 | 0.115 | 0.122 | **1.048** |
| `c-msc-rs` vs `m-msc` | 81.3 | 83.0 | 0.114 | 0.116 | **1.005** | 74.8 | 75.4 | 0.121 | 0.122 | **0.998** |
| `c-msc-heap` vs `m-msc-diet` | 79.9 | 80.4 | 0.112 | 0.112 | **0.995** | 76.2 | 75.1 | 0.123 | 0.122 | **0.987** |
| `c-msc-rs` vs `m-msc-diet` | 81.3 | 80.4 | 0.114 | 0.112 | **1.001** | 74.8 | 75.1 | 0.121 | 0.122 | **1.002** |

At N = 2,000, the per-round ratios spread ±3–6 % on the M2 Pro (min/max in the CSV's `pair` lines). The medians sit
within ±2.6 % of 1.000, with no consistent sign. N = 5,000 (in the CSV) agrees: every pair 0.97–1.02, except
`c-msc-bytes`, which is 1.041 on the M2 Pro and 1.082 on the M5 Max.

### Per-draw GPU overhead (from N = 20,000, ns per draw)

| cost | M2 Pro classic | M2 Pro MTL4 | M5 Max classic | M5 Max MTL4 |
|---|---|---|---|---|
| a draw vs an instance (`once − inst`) | 7.8 | 7.7 | 4.3 | 4.3 |
| indexed instead of non-indexed (`once-idx − once`) | +0.9 | +0.9 | +0.5 | +0.5 |
| rebinding the constants buffer (`buf − once`) | +3.8 | +3.8 | +3.3 | +3.1 |
| rebinding a texture (`tex − once`) | +4.1 | +4.3 | +3.6 | +3.3 |
| MSC root signature per draw, root buffer (`msc − once-idx`) | +5.2 (`c-msc-heap`) | +5.3 (`m-msc`) | +4.2 | +4.3 |
| MSC root signature via `setBytes` | +4.1 (`c-msc-bytes`) | n/a | +2.4 | n/a |
| everything, M4DX pattern (`m-msc − inst`) | 13.9 (`c-msc-heap`) | 13.9 | 9.0 | 9.1 |

For HZD's ~2,400 draws per frame (native D3D12 count, `bench/results/pc-rx6700xt-ridegrass-frame.csv`), the whole
per-draw draw + binding overhead is about **33 µs per frame on the M2 Pro, with either API**.

The M5 Max's absolute times at N = 2,000–5,000 depend on context. In the 5-arm residency phase they were 30–55 %
lower than in the 23-arm main phase (e.g. `m-once` 32.9 vs 43.7 µs at N = 2,000), for classic and MTL4 arms alike.
N = 20,000 and the M2 Pro don't show this. Pairs are always compared within one phase, so the ratios are unaffected.

### Residency-set size (N = 20,000, µs, M2 Pro / M5 Max)

| residency set | `m-once` | `m-msc` | `m-msc-diet` | `c-msc-rs` (classic queue + set) | `c-msc-heap` (no set, control) |
|---|---|---|---|---|---|
| base: heap + ring (2 allocations, 35 MB) | 312.8 / 141.0 | 436.5 / 235.5 | 433.7 / 235.4 | 443.0 / 234.8 | 435.8 / 235.1 |
| + 1,000 × 16 KB (1,002, 50 MB) | 306.9 / 141.0 | 429.1 / 235.7 | 430.2 / 234.7 | 437.0 / 236.0 | 434.7 / 234.7 |
| + 50,000 × 16 KB (50,002, 816 MB) | 306.2 / 141.1 | 435.8 / 235.6 | 431.6 / 235.3 | 432.3 / 236.2 | 427.2 / 236.2 |
| + 1,000 × 4 MB (1,002, 4.0 GB) | 308.8 / 140.8 | 429.4 / 235.2 | 432.7 / 236.9 | 431.2 / 234.9 | 432.0 / 234.7 |
| + 4 × 1 GB (6, 4.1 GB) | 304.2 / 141.0 | 430.5 / 235.3 | 426.1 / 234.9 | 433.9 / 235.0 | 427.9 / 234.6 |

No column moves more than 3 % across set sizes, and no column moves in a consistent direction; if anything, the biggest sets are slightly faster. In-phase pair ratios (MTL4 vs classic, MTL4 vs
classic + set): 0.975–1.026 on the M2 Pro and 0.987–1.017 on the M5 Max, at every set size and every N. The cost of
a large set shows up only on the CPU, at commit: 50,002 allocations take 101–120 ms; 4 GB takes 64–88 ms on the
M5 Max and 144–361 ms on the M2 Pro. That is a one-off cost, not a per-frame one.

### CPU encode time (secondary; arm64 native, N = 20,000, ns per draw, median)

| | once | once-idx | buf | tex | buftex | bytes / ring | msc (heap) | msc-use | msc-bytes | msc-rs |
|---|---|---|---|---|---|---|---|---|---|---|
| M2 Pro classic | 62 | 58 | 114 | 113 | 119 | 92 | 107 | 122 | 97 | 107 |
| M2 Pro MTL4 | 71 | 75 | 120 (rebind 114) | 121 | 115 (rebind 119) | 90 | **120** (`m-msc`), 104 (`m-msc-diet`) | | | |
| M5 Max classic | 43 | 46 | 88 | 80 | 102 | 98 | 101 | 113 | 95 | 95 |
| M5 Max MTL4 | 48 | 50 | 85 (rebind 87) | 106 | 119 (rebind 117) | 98 | **112** (`m-msc`), 95 (`m-msc-diet`) | | | |

These are noisy (±10 %; the CPU also runs the previous batch's completion handlers), and M4DX runs under Rosetta, so
its absolute numbers are higher (research/cpu_profile_hzd.md). The pattern holds on both machines:
- M4DX's default per-draw pattern costs ~11–13 ns/draw more CPU time than D3DMetal-3.0-like classic binding.
- `M4DX_BIND_DIET` brings it level with classic.
- Table `setTexture` costs ~8–26 ns/draw more than `setFragmentTexture`, but M4DX doesn't bind textures through the
  table.

At 2,400 draws that is ≤30 µs of CPU per frame.

## Conclusions

1. **No classic binding or residency API costs less GPU time than its Metal 4 counterpart on Apple8, except
   `setBytes` for the root signature.** M4DX's exact pattern (`m-msc`) costs 1.002× D3DMetal-3.0-like `useHeap`
   binding at 20,000 draws, and 1.000× at 2,000. It also matches:
   - per-draw `useResource`: 0.986×;
   - bulk `useResources`: 0.993×;
   - a residency set on the classic queue: 0.986×.

   The M5 Max control gives the same ratios.
2. **Residency sets are not an Apple8 GPU cost.** Growing the set from 2 to 50,002 allocations, or to 4.1 GB, changes
   GPU time by <2 % on both machines and on both APIs. A residency set on a classic queue costs the same GPU time as
   `useHeap`/`useResource`. So M4DX's single large device-wide set is fine.
3. **`setArgumentTable` per draw costs no GPU time** (`m-buf-rebind`, `m-buftex-rebind` and `m-msc` vs the variants
   that bind once: all within ±1 %). `M4DX_BIND_DIET` saves only CPU (~15 ns/draw), as research/metal_call_diet.md
   found.
4. **The one cheaper classic API is `setVertexBytes`/`setFragmentBytes` for MSC's top-level argument buffer.** It
   saves 1.1 ns/draw on the M2 Pro (ratio 1.051 at 20,000 draws, 1.026 at 2,000) and 1.8 ns/draw on the M5 Max (1.183
   / 1.048). It helps only when the shader dereferences pointers held in the bytes: `c-bytes` vs `m-ring` (constants
   read directly) is 1.00 on both machines. The likely mechanism is that the driver preloads inline bytes, so the
   pointer chase starts one level earlier (inferred, not verified). M4DX can't adopt it:
   - Metal 4 has no `setBytes` (research/metal4.md), so M4DX would have to encode draws on classic render encoders.
   - The saving is larger on the M5 Max, which has no gap, so it can't explain an Apple8-only difference.
   - At ~2,400 draws it is worth ~3 µs per HZD frame on the M2 Pro, far below the measurement noise of a live frame.
5. **Total per-draw overhead is ~14 ns/draw on the M2 Pro for M4DX's pattern, with either API**: ~33 µs per HZD frame.
   Even if all of it were MTL4-only, it would be two orders of magnitude short of a 22 % frame-level gap.
6. **Next.** The Apple8 gap is not in per-draw binding or residency. The remaining m3vm4 topics are pass/encoder
   structure, barriers and fences, shader compilation path, and mixing queues.

Not covered here:
- whether a classic-made resource or PSO works in an MTL4 encoder: yes for PSOs, heaps, textures and buffers, which
  this bench uses from both APIs in one process;
- classic and MTL4 queues chained through one `MTLSharedEvent` in one "frame": this bench does that for every batch,
  with no errors and correct images.
