# Cost model: Metal 4 render/compute encoders (Phase 0, B1/B2/B3/B7)

Machine: **Apple M5 Max (40-core GPU), 64 GB, macOS 27.2.1, SDK 27.2**. Not the M2 Pro the plan's HZD numbers came from (see "Open questions").
Tool: `bench/encbench.m` (build line at its top). Raw data: `bench/results/m5max-2026-12-03.csv` (all), `m5max-2026-12-03-b2full.csv` (B2 with full-screen draws).
Method: each sample is one commit, run alone (wait for completion before the next), timed with `MTL4CommitFeedback` GPUStartTime/GPUEndTime; 8 warm-up + 40 measured reps, median reported; 2 s GPU warm-up at start. "Per unit" = (T(N) − T(1)) / (N − 1), i.e. the marginal cost of one more encoder or barrier.

## Results

### Per extra render encoder (B1/B2), median, µs

| Case (1920x1200 unless noted) | no sync | fence chain / queue barrier |
|---|---|---|
| Empty or tiny draw, Load/Store or DontCare, any size up to 4K, any attachment count | **5–8** | 7–20 |
| Memoryless 4×RGBA16F+D32, Clear/DontCare, any size | **5** (floor) | — |
| Clear/Store, tiny draw, 1×RGBA8 → 4×RGBA16F+D32, 720p → 4K | 7–135 (area × attachments; clear writes every tile) | +0–25 |
| **Pass split mid-frame, full-screen draws** (Load/Store between halves), 1×RGBA8+D32 | **16** | 28 |
| same, 4×RGBA16F+D32 (G-buffer-like) | **36** | 47 |
| same, D32 2048² (shadow-map-like) | **3–6** | 9 |
| Draw inside one merged encoder (for comparison) | 0.2–4 per draw | — |

### Parallel-recorded pass (B7): 512 draws, 4×RGBA16F+D32, split over P command buffers

| P | 1 encoder (ideal) | suspend/resume across P CBs | P separate encoders, Load/Store | + fence chain |
|---|---|---|---|---|
| 4 | 77 µs | 77 µs | 167 µs | 261 µs |
| 8 | 77 µs | 77 µs | 310 µs | 458 µs |
| 22 (HZD G-buffer) | 77 µs | **77 µs** | 449 µs | 622 µs |

### Barriers (B3), per barrier, µs

| Barrier | Cost |
|---|---|
| Render encoder, `barrierAfterEncoderStages:Vertex beforeEncoderStages:Vertex` between draws | **3–5** |
| Render encoder, Fragment→Vertex and Fragment→Fragment | ~0 (**suspicious: may be a no-op or not honoured, see Q-B3**) |
| Compute, one encoder, Dispatch→Dispatch barrier | 0.6–0.7 |
| Compute, a new encoder per dispatch (no sync / queue barrier / fence) | 6–8 |

Run-to-run noise: small cases (< 0.1 ms total) vary up to ±50% between runs (B3 "none" was 0.019 ms in one run, 0.059 ms in another). Compare the large-N rows; treat single small numbers as ±5 µs.

## Fitted model (M5 Max)

```
render encoder      = 5–8 µs fixed
                    + clear cost   ≈ area × Σ attachment bytes / ~2 TB/s  (only Clear actions; compressed fast-clear)
                    + split cost   ≈ touched area × Σ attachment bytes × 2 / ~2.3 TB/s (Load + Store of touched tiles)
                    + 7–12 µs if it starts with a fence wait or queue barrier (pipeline drain)
compute encoder     = 6–8 µs fixed; in-encoder barrier 0.7 µs
suspend/resume      = 0 (equivalent to one encoder)
VS→VS barrier       = 3–5 µs inside a render encoder (cheaper than splitting, 16–47 µs)
```

Note on the "split cost" bandwidth: ~2.3 TB/s is above the M5 Max's DRAM bandwidth, so the benchmark's smooth gradient content is being compressed. Real game content compresses less: **treat the split cost as a lower bound** and expect 1.5–3× more on real frames.

## What this means for the plan

1. **The per-encoder fixed cost on the M5 Max is small (5–8 µs), not 0.5–1.4 ms.** The plan's hypothesis that "empty" render encoders are expensive does **not** hold on this GPU. The biggest empty-ish encoder measured (4K, 4×RGBA16F+D32, Clear/Store) costs 0.13 ms.
2. **Splitting a pass that covers the screen does cost something: 16–47 µs per split** at 1920x1200, more with real content and at higher resolutions. That is the real target for merging.
3. **The fence chain roughly doubles the cost of a boundary** (+7–12 µs each). A dependency tracker that drops unnecessary waits saves that directly.
4. **Suspend/resume is free.** Turning HZD's 22-command-list G-buffer into one logical pass saves 0.37–0.55 ms per frame in this synthetic case. Keep it in the design.
5. **Order of magnitude for a 216-encoder frame (HZD):** 216 × (16–47 µs) ≈ **3.5–10 ms** of boundary cost on the M5 Max, before compression losses. Merging half the boundaries and removing most waits could save roughly 2–6 ms. That's worthwhile, but it does **not** explain the 17.3 ms all-null frame on the M2 Pro.
6. **Prefer merging with a VS→VS barrier** (3–5 µs) over splitting the encoder (16–47 µs) when a VS-written UAV forces a dependency.
7. Compute: put consecutive dispatches/copies in one compute encoder with barriers (0.7 µs) instead of one encoder each (6–8 µs).

## Open questions (must answer before P1)

- **Q-gen: is the M2 Pro different?** The HZD measurements (0.5–1.4 ms "empty" encoders) came from an M2 Pro. Either older GPUs have a much larger per-encoder cost, or HZD's encoders were not empty (full-screen geometry still rasterised with null shaders, MSAA, many/large attachments, or fence-wait stalls counted as encoder time). **Next step: run `bench/encbench all` on the M2 Pro** and compare with this file. It's a standalone binary; it needs macOS 26+ only.
- **Q-hzd: what do HZD's 1 ms encoders actually contain?** Needs a capture on the M2 Pro (attachment formats, sizes, sample count, load/store actions, draw count, coverage) from the existing hzprof shim.
- ~~Q-B3~~ **Answered (bench/fvbarrier.m, 200 trials per case): a Fragment→Vertex barrier inside one render encoder is NOT honoured.** Draw 0's fragment write was never visible to draw 1's vertex shader (0/200), with or without the barrier, and with any stage combination. Vertex→Vertex writes were visible in 200/200 trials even without a barrier (not a guarantee). The compiler also warns about "writable resources in non-void vertex function" (vertex shaders may run more than once per vertex on TBDR).
  **Planner rule:** a PS-written UAV read by a later draw's VS in the same pass **forces an encoder split**. VS→VS can stay in one encoder with a `barrierAfterEncoderStages:Vertex beforeEncoderStages:Vertex` (3–5 µs). PS→PS within an encoder (raster-ordered or not) still needs its own test.
- Real-content compression: repeat B2 "vs_full" with noisy, incompressible output to get a realistic bandwidth number.
