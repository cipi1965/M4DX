# Classic Metal vs Metal 4 on Apple8: which classic APIs are cheaper? (2026-12-07)

**Question (Matteo).** On the M2 Pro (Apple8), both Metal 4 stacks (M4DX, D3DMetal 4.0b3) do ~22 % more GPU work per
HZD frame than D3DMetal 3.0, which uses classic Metal. Which classic Metal 3 APIs cost less GPU time than their Metal 4
counterparts on Apple8?

**Machines.**
- M2 Pro 16-core GPU (Apple8), 32 GB, macOS 27.0.1. Runs over SSH, headless, on AC power.
- Control: M5 Max 40-core GPU, macOS 27.2.1.

**Method.**
- Five standalone benches, each running the same work in both APIs and checking that the output is equal.
- Arms interleaved ABBA; GPU time and Mcycles from `bench/gpufreq`.
- Every round ran at the top clock step (1398 MHz on the M2 Pro, 1620 MHz on the M5 Max), so no round was dropped.

## Answer

The Metal 4 API path is **not** generally more expensive on Apple8. Shaders, render passes, binding/residency,
copies and synchronisation all cost the same as their classic equivalents, within a few percent, and some cost less.
The Apple8-specific costs are in two narrow places, and M4DX hits both of them:

| Area | Doc | Result on the M2 Pro |
|---|---|---|
| Shader codegen and execution (pipeline from classic or MTL4Compiler × classic or MTL4 queue) | [m3vm4_shader.md](m3vm4_shader.md) | identical, ±0.2 % on all 6 workloads, MSC 4.0b3 shader included |
| Render passes and attachments | [m3vm4_pass.md](m3vm4_pass.md) | equal, or MTL4 cheaper (clear/depth −28 to −32 %); MSAA clear→resolve +4–5 % |
| Per-draw binding, argument tables, residency sets | [m3vm4_bind.md](m3vm4_bind.md) | ±1.5 % at 20k draws; residency set size has no effect |
| Barriers, fences, events | [m3vm4_sync.md](m3vm4_sync.md) | 16/25 pairs within ±3 %; MTL4 compute-encoder boundary 10–20 µs (classic back-to-back encoders free) |
| Copies, timestamps, submission | [m3vm4_copyts.md](m3vm4_copyts.md) | copies equal; **timestamps much dearer on Apple8**; shared-event signal leaves 10–23 µs of GPU idle |

## Apple8-specific costs that M4DX pays

1. **GPU timestamps (the biggest).**
   - An MTL4 stamp between encoders, which is how M4DX implements `EndQuery`, costs **14.2 µs on the M2 Pro** vs
     0.07–0.39 µs on the M5 Max.
   - `resolveCounterHeap` costs **110–132 µs per call** vs 23–38 µs.
   - At HZD's rate (~14 stamps, ~9 resolves per frame) that is ~1.2–1.4 ms per frame on the M2 Pro.
   - Classic stage-boundary samples cost ~0, which is what D3DMetal 3.0 can use.
   - Fix within MTL4: `M4DX_TS_MODE=cpu` (#259) removes the resolves. Writing each stamp into the encoder that holds the
     preceding work, instead of between encoders, would remove the stamp cost too (to do).
2. **Shared-event signals after each commit.**
   - Each `MTLSharedEvent` signal leaves the GPU idle for 10–23 µs on Apple8; it costs ~0 on the M5 Max.
   - A non-shared `MTLEvent` costs ~0. Where only the GPU waits on a value, it could replace the shared event.
3. **Back-to-back compute encoders.**
   - Each MTL4 compute-encoder boundary costs 10–20 µs on the M2 Pro (3–7 µs on the M5 Max).
   - Classic back-to-back compute encoders without a fence cost nothing.
   - Folding M4DX's ECL / tail-barrier encoders into a neighbouring encoder removes these. Upper bound ~1.1 ms/frame;
     not measured on its own.

## Not Apple8-specific, but worth acting on

- **PixelFormatView** costs the same in both APIs.
  - It adds +67–72 % to RGBA16F render-target passes, and +68 % to a 4-RT G-buffer, on the M2 Pro (+31 % on the M5 Max).
  - M4DX sets it on every texture.
  - #254 (narrow it; keep it on RT+UAV textures, because HZD samples its own attachment) gained nothing on the M5 Max.
    The M2 Pro needs its own run.
- **Pass-start queue barriers whose before-stages include Vertex** cost ~9 kcycles each, on both GPUs.
  M4DX's UAV/SRV barriers still include geometry stages.

## Correctness finding

**In-pass Fragment→Fragment barriers do nothing, in either API.**
- Neither classic `memoryBarrier` nor MTL4 encoder barriers make another pixel's write visible to a later draw in the
  same pass.
- M4DX's `Sync::in_pass` relies on them, so cross-pixel UAV dependencies inside a pass are unsafe. Splitting the pass
  gives correct results.
- This is a candidate for missing-geometry bugs. See m3vm4_sync.md.

## Mixing classic and Metal 4

It works in every combination tried:
- classic-made PSOs, heaps and textures in MTL4 encoders (M4DX already does this);
- MTL4 PSOs in classic encoders;
- a classic queue and an MTL4 queue in one frame, chained by `MTLEvent` / `MTLSharedEvent`, with data verified.

No classic API found here is cheaper enough to justify a hybrid queue. Classic counter sample buffers can't be attached
to MTL4 encoders.

## Limits

- Microbenches with small synthetic shaders, which don't add up to a frame: the ~22 % live gap is still not fully
  accounted for.
- Next: live HZD A/Bs on the M2 Pro of `M4DX_TS_MODE=cpu` and of #254's narrow PFV mode. Then a per-pass trace of
  D3DMetal 3.0 vs M4DX on the M2 Pro, to find which passes carry the rest.
