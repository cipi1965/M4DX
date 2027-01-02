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

## M2 Pro (2026-12-04, Gioele's machine)

Machine: **Apple M2 Pro (16-core GPU), 32 GB, macOS 27.0.1 (26A434)**. Same binary as above, plus a new `--heat MS` option.
Raw data: `bench/results/m2pro-2026-12-03.csv` (cold, same method as the M5 Max run) and `bench/results/m2pro-2026-12-04-heat2.csv` (`--heat 2`).

### Method note: run the samples "hot"
Each sample is one short commit (often < 0.2 ms) followed by an idle CPU wait, so the GPU is mostly idle and
**DVFS lowers its clock**. On the M2 Pro this inflates small costs by 2–3×, and noisily: the cold run put the empty-encoder
fixed cost at 27–40 µs and B7's single-encoder ideal case at 0.48 ms in one config but 0.16 ms in the next.
`--heat MS` commits ~MS ms of ALU work right before every sample, on the same queue and gated by an `MTLSharedEvent`, so it
never overlaps the timed commit. With `--heat 2`, min ≈ median in almost every row. Games keep the GPU busy, so **the hot numbers
are the relevant ones.** The M5 Max table above was measured cold: re-run it with `--heat 2` before comparing small costs
(it may move less: newer GPUs ramp faster, unverified).

### Results (hot), per extra encoder or barrier, µs; M5 Max cold and hot for reference

M5 Max hot columns: Matteo's re-run with `--heat 2` (M5 Max 40-core GPU, macOS 27.2.1, `bench/results/m5max-2026-12-04-heat2.csv`,
committed separately). "—" = not re-measured hot.

| Case (1920x1200 unless noted) | M2 Pro no sync | M2 Pro fence chain | M5 Max cold, no sync | M5 Max hot, no sync | M5 Max hot, fence |
|---|---|---|---|---|---|
| Empty or 1 tiny draw, Load/Store or DontCare, 1–4 RTs ± depth | **11–14** | 12–14 | 5–8 | **~2** | +2.5–3 |
| Clear/Store, 0 draws, 1×RGBA16F+D32 / 4×RGBA16F+D32 | 11 / 19 | 11 / 18 | 21 / 28 | — | — |
| **Pass split, full-screen draws**, 1×RGBA8+D32 | **30** | 36 | 16 | **10** | 15 |
| same, 4×RGBA16F+D32 (G-buffer-like) | **109–113** | 116 | 36 | **44** | 51 |
| same, D32 2048² (shadow-map-like) | **25–27** | 32 | 3–6 | **3.7** | 10 |
| Pass split, tiny draws (any targets) | 7–14 | 10–15 | 3–7 | — | — |
| Full-screen draw inside one merged encoder | 2–3 (1 RT), 3–8 (4 RT) | — | 2.5–4 | — | — |
| VS→VS barrier inside a render encoder | 3.3 | — | 3.6 | 2.7 | — |
| F→V / F→F barrier inside a render encoder | ~0 (not honoured, see fvbarrier) | — | ~0 | — | — |
| Compute: barrier inside one encoder / new encoder per dispatch | 1.2 / 7.9 | 14 (fence or queue barrier) | 0.7 / 6–8 | — | — |

B7 (512 draws, 4×RGBA16F+D32, split over P command buffers), ms per pass:

| P | 1 encoder | suspend/resume | P encoders, Load/Store | + fence chain |
|---|---|---|---|---|
| 4 | 0.157 | 0.158 | 0.460 | 0.528 |
| 8 | 0.157 | 0.156 | 0.893 | 1.019 |
| 22 (HZD G-buffer) | 0.156 | **0.156** | 1.058 | 1.209 |

M5 Max hot, P = 22: ~0.5 ms as separate encoders vs 0.077 ms suspended/resumed.

### What changes on the M2 Pro

1. **The fixed cost per encoder is ~2× the M5 Max's (11–14 µs), but still small.** It doesn't explain 0.2–1.4 ms "empty" encoders either.
2. **Splitting a pass that covers the screen costs ~3× more on the M2 Pro**: ~110 µs per split for a G-buffer-sized
   4×RGBA16F+D32 target, ~30 µs for 1 RT + depth, ~25 µs for a 2048² shadow map. The cost tracks touched area × attachment
   bytes, i.e. tile load + store, consistent with lower memory bandwidth (M2 Pro 200 GB/s vs M5 Max). Merging matters more on older GPUs.
3. **HZD's G-buffer (22 parallel lists) as 1 suspended/resumed pass instead of 22 encoders saves ~0.9 ms per frame on the M2 Pro**
   (synthetic case; ~0.4 ms on the M5 Max).
4. **The fence chain itself is cheap on the M2 Pro (+2–7 µs per boundary; 14 µs between compute encoders).** P6 merging
   (splits ~30–110 µs) is worth more per boundary than P5's sync relaxation. The hot M5 Max re-run shows **the same ordering**
   (empty encoder ~2 µs, fence +2.5–3 µs, but a 4×RGBA16F+D32 split 44 µs): the cold M5 Max table overstated fixed and sync
   costs. On both GPUs a boundary's cost is dominated by **tile load/store bandwidth**, so merging + load/store inference come
   first and sync relaxation second. The M5 Max is ~2.5× cheaper per split, so the planner's model stays per GPU family.
5. Same correctness facts as the M5 Max: F→V barriers inside a render encoder are no-ops (cost ~0); VS→VS costs ~3 µs, cheaper than any split.

Fitted (M2 Pro, hot):
```
render encoder   = 12 µs fixed
                 + split cost ≈ touched area × Σ attachment bytes × 2 / ~0.8 TB/s   (4×RGBA16F+D32 full screen: 110 µs)
                 + 2–7 µs if it starts with a fence wait or queue barrier
compute encoder  = 8 µs fixed (14 µs with a fence/queue barrier); in-encoder barrier 1.2 µs
suspend/resume   = 0
VS→VS barrier    = 3.3 µs
```

## Two queue barriers of one kind on an encoder act as one (2027-01-01, both machines)

`bench/vfover.m`: pass A (fragment work) and pass B (vertex work) share a depth buffer. GPU ms per pair, median of 15, macOS 27.2.1.
`p` = producer Vertex|Object|Mesh -> the same, `P` = producer render stages -> Fragment|Tile|Dispatch|Blit (both at A's end);
`q` = consumer Vertex|Object|Mesh -> the same, `Q` = consumer Fragment -> Fragment (both at B's start).

| Case | M2 Pro (`260 700 600000`) | M5 Max, 40 cores (`700 440 2400000`) |
|---|---|---|
| no barrier | 2.333 | 1.880 |
| full barrier | 2.484 | 2.029 |
| `p` alone / `P` alone | 2.334 / 2.334 | 1.864 / 1.848 |
| **`p` + `P`** | **2.487** | **2.017** |
| **`q` + `Q`** | **2.485** | **2.037** |
| `p` at A + `Q` at B | 2.335 | 1.897 |
| `p` at A, `P` in an empty render / compute encoder after A | 2.335 / 2.333 | 1.857 / 1.858 |

Two producer barriers of one encoder, or two consumer barriers, cost as much as one barrier with the union of their stages: `p` + `P`
behaves like geometry|Fragment -> geometry|Fragment, so B's vertex work waits for A's fragment work although neither barrier asks for it.
One producer and one consumer stay separate. (Inferred from GPU times; Apple doesn't document it.)

### The same at a pass start: "vertex waits for compute" (2027-01-02, M2 Pro)

`bench/vffence.m`: pass A (fragment work), a small compute pass C, pass B (vertex work). B's fragment work waits for A's (a queue barrier at
B's start), B's vertex work has to wait for C only. GPU ms per set, median of 15, macOS 27.2.1, default sizes.

| How B's vertex work waits for C | GPU ms |
|---|---|
| not at all | 0.363 |
| full Fragment -> Vertex wait | 0.395 |
| **second queue barrier in B, Dispatch -> Vertex** (at the start or in the middle of the pass) | **0.396** |
| fence: C updates it, B waits with its vertex stage (at the start or in the middle of the pass) | 0.362 |
| producer barrier Dispatch -> Vertex at C's end | 0.362 |

`bench/vfcheck.m` counts stale reads of the vertex shader, 300 rounds each: 298 rounds with stale values without a wait, 0 with the queue
barrier, the fence and the producer barrier, also when the wait comes after the pass's first draw.
`M4DX_COMPUTE_PRODUCER=1` uses the producer barrier. In HZD 5.1 % of the encoded render passes merged the two barriers (at most about 10 per frame at 188 encoders per frame), with the switch none.
