# Where the translation itself costs time, and what to try next (2026-12-24)

**Scope (Matteo, 2026-12-24):** only work that exists because M4DX, MSC, Wine or our Metal mapping sits between the game and the GPU. Not
upscalers, frame generation, game settings, vendor ids or lower picture quality.

**How this was found:** reading the code on main (9fa2ae5), Apple8 machine code from `metal-tt`, and logs and traces the M2 Pro session made
earlier. Every idea was checked a second time by someone who hadn't proposed it. Unless a line says "measured", the milliseconds are estimates
for the 16-core M2 Pro, and "chance" is a judgement of how likely a measurable gain is. Three small benchmarks have run on the M2 Pro since
(results below). What games have shown up to 2026-12-25 is written into the rows.

## Short version

- In Returnal and HZD no single large cost is left. With each estimate multiplied by its chance, the GPU ideas are worth about 0.45 ms of a Returnal
  frame and 0.35 ms of an HZD frame, around 2 % each. `RTC_FB_IGNORE` (+1.2 % in HZD, measured) is extra.
- **The occlusion-query kernel was far more expensive than expected** (0.46 us per step, measured). That is 0.22 ms in Returnal. Satisfactory's menu
  issues about 1,850 queries per frame, not the 7,800 of #320. The fix gave it +4.9 % fps (measured) and is on main (#351).
- Parked after review: cheaper divisions in vertex shaders (branch `shader-rewrites`, unfinished).
- Most CPU savings don't raise fps while a game is limited by the GPU. They matter for CPU-limited scenes and for stutter.
- The largest blocks nobody has broken down are compute in Returnal (10.6 ms) and in HZD (5.0 ms). Traces that already exist may be enough.

## GPU ideas, ranked by estimate times chance

| # | Extra work today | Estimate per frame | Chance | Next step, and when to drop it |
|---|---|---|---|---|
| 1 | **Divisions in vertex shaders.** MSC marks position maths as exact, and Apple's exact divide takes 25-31 instructions | Returnal 0.17-0.33 ms, HZD 0.04-0.14, Hellblade 0.03-0.13 | 0.55 | **Parked** after review (design below) |
| 2 | **HZD's small passes.** 81 one-draw passes in 8 chains, each a render pass of its own; five shaders make 51 of them | HZD 0.15-0.45 (ceiling 0.7), Returnal at most 0.2 | 0.35 | Benchmark one chain as passes against dispatches |
| 3 | **HZD's G-buffer pass is split by a depth copy.** Readers of the copy could use the source while nobody writes it | HZD about 0.35 | 0.3 | **Dropped** |
| 4 | **Waits held for fences only the CPU signals** (a mode of #343) | Hellblade 0.13-0.35 | 0.4 | **Measured** as #343's `hold` mode: Hellblade +3.8 % fps, HZD 0, Satisfactory -10 %. Not a default as it is |
| 5 | **Vertex data read byte by byte** because the stride is dynamic (Apple7/8 only) | Returnal about 0, HZD unknown | 0.2 | **Dropped** |
| 6 | **Compute encoders that hold only a barrier**, 16.5 of 20.5 per Returnal frame | Returnal 0-0.2 | 0.45 | Branch boundary-idle 3ca0ca6 in Returnal |
| 7 | **Float-to-half conversion** takes about 10 instructions more than it needs | Returnal 0.05-0.2 | 0.5 | Build: bit-exact for all 4,278,190,082 non-NaN floats. vkd3d `test_fp16_rounding_behavior_legacy` is the gate |
| 8 | **HZD's G-buffer has a target most shaders never write**, which weakens hidden-surface removal | HZD 0.06-0.36 | 0.3 | Log the draw order first. If shaders that write it are mixed through the pass, drop it |
| 9 | **Occlusion queries are added up on one GPU thread** while everything waits, about 487 steps | Returnal 0.15-0.22, Satisfactory's menu possibly several ms | 0.7 | **Done:** on main (#351). Satisfactory's menu +4.9 % fps, measured, with about 1,850 queries per frame |
| 10 | **Read-only depth is stored and loaded again** (ATT_TRIM, x-frag 4803be4) | Returnal 0.07-0.2 | 0.25 | The branch only drops depth that a pass neither tests nor writes, so it can't reach this whole estimate. Hellblade: no measurable change. Low priority |

Only in the first session after an install or a resolution change: `RT_COMPRESS` has to learn the profile again, which costs HZD 1.2 ms per frame
(measured). A profile that survives a size change needs a matching rule. "Within one pixel of the scaled size" fails: HZD has a 904x588 target at
1814x1178, where exact half would be 907x589. Two real profiles from the M2 Pro would show what rule works.

## CPU ideas

| # | Extra work today | Estimate per frame | Next step |
|---|---|---|---|
| 1 | **Helper chunks encoded twice.** 4.5 of 5.8 cuts per Returnal frame land inside an open pass, and that chunk is thrown away. Each bad cut also ends the pass, so about 2 passes per frame are split on the GPU | 0.5-0.9 ms of the submit thread (arm64), 0.9-1.5 (Rosetta), plus 0.05-0.1 ms GPU | Build: move the cut to the next clean boundary. Leaving it out saves nothing. Take `M4DX_CHUNK_EI` (10b9cef) into the same change: 2.2 cuts follow a list of only state, 2.3 follow ExecuteIndirect |
| 2 | **A queue Wait drains the encode thread on the game's thread** (3.8 ms FEX, 5.8 ms Rosetta in Returnal, measured) | two models give 0.6-1.3 and 1.5-2.5 ms saved | `M4DX_WAIT_SKIP_REACHED=1` together with `M4DX_PRESENT_ASYNC=1`, in a CPU-limited scene. Run the vkd3d suite with it before any default |
| 3 | **Descriptors are read back from write-combined memory** for each draw's hazard check | Returnal 0.2-0.65 ms (Rosetta), 0.05-0.1 (arm64); HZD 0.1-0.25 (Rosetta) | In `resolve_with`, read the ID word first and the address only when the ID is 0; then a cached heap (`d3d12_main.cpp:425`). `bench/descread.m` shows the price |

`bench/descread.m` on the M5 Max (2026-12-24, busy machine): one slot costs about 120 ns through Rosetta, 60 with only the ID word and 6 from cached
memory; native arm64 about 65 ns.

**Done for idea 3 (2026-12-26):** shader-visible heaps are cached shared memory now, and a draw looks its heap up once instead of once per slot. M5 Max, macOS 27.2.1,
`bench/descread.m`, 8 slots, only the ID word: 508 -> 13 ns through Rosetta, 129 -> 27 ns on arm64. `bench/descheap.m`: writing a slot 0.44-0.46 -> 0.56-0.57 ns; GPU reads
0.337 -> 0.375 ms and 0.199 -> 0.210 ms per 8 million slots, inside the quartiles of both. The Mac was busy with tests. Not measured in a game.

## Built already, waiting for a run or a decision

| Item | What is known | Missing |
|---|---|---|
| `RTC_FB_IGNORE` (x-hzd 8c4c625) | HZD 50.7 -> 51.3 fps, measured, 2 runs per arm | A decision; take fa807d69 off the list first (rtc_feedback.md calls it unsafe) |
| #343 wait gate | Hellblade 88.8 -> 93.1 and 89.0 -> 91.6 fps, measured; p99 was worse in one series | HZD popcheck, Hellblade and Satisfactory runs |
| `STATE_DIET` (main, #255) | M5 Max: -2.4 % encode CPU | A run on the M2 Pro |
| `PASS_MERGE` (4eb86d9) | about 0.3 ms, never timed | Rebase, tests |
| `MSC_FLAGS=520` | M5 Max: -1.4 % GPU. The M2 Pro run used a 960x600 eye and says nothing about full size | A decision, because it removes bounds checks |
| `DISPATCH_OVERLAP=2` (e416b25) | Returnal -0.32 ms, 2 runs | Correctness work and the owner's explicit yes: it changes synchronisation |

## Design: divisions in vertex shaders

In the DXIL pass (`m4dx_rewrite.cpp`, next to `f16RTZ`), replace every division that carries fast-math flags in a vertex shader:

    a / b                 ->  r = rsqrt(|b|);  a * (b < 0 ? -r*r : r*r)
    a / sqrt(d)           ->  a * rsqrt(d)
    a / max(k, sqrt(d))   ->  a * rsqrt(max(d, k*k))        (k a positive constant)

More than half of the divisions in Unreal's shaders have a divisor of the last two kinds. The choice depends only on the division's own operands, so
two shaders with the same position maths get the same code. About 40 lines there and 15 in `dxilconv.rs`, switch `M4DX_VS_FAST_DIV=1`, off by default. Divisions the game marked `precise` stay as they are.
Position maths must give the same bits in every shader that computes it, otherwise a depth-equal pass drops pixels. Tests (offline, Apple8 code run in
an emulator):

- 32 position expressions, each in a shader alone and in one that also uses the parts, 180 random inputs. Today 2 expressions differ in the last bit
  (MSC regroups `x/y*z` and `(1.0/x)*y`); with the new form 0 differ.
- 120 shaders from the local cache, linked with a pixel shader that reads every output: all convert. Unreal set -30.6 % instructions in total but only
  -1.5 % for the median shader; seven big shaders carry 64 % of the saving. HZD set -6.6 %, median 0. Three shaders use a few more registers, but
  none falls to a lower thread count, and 18 move to a higher one.

Before merging: Returnal A/B on the M2 Pro (at least 4 runs per arm, vertex time from a trace), HZD popcheck, and a new small test that writes depth with
one vertex shader and tests EQUAL with another. An optional second arm is `M4DX_MSC_FLAGS=541` (flag 16 also removes today's two differences).

## Benchmarks (`bench/`)

Run on an idle GPU. Together they take about a minute.

| Program | Question | Reading the result |
|---|---|---|
| `vfetch` (`--code` compiles only, no GPU work) | What do byte-by-byte vertex reads cost? The M2 Pro's driver does make them: `--code` gave pos 140 / 278 bytes, ue 206 / 400, full 230 / 662, packed 198 / 344 (fixed / dynamic, macOS 27.2.1, 2026-12-24). The M5 Max: 232 / 254, 294 / 330, 304 / 368, 302 / 374 | The shaders are tiny, so the time ratio is an upper bound |
| `queryops` | Price of the one-thread query kernel | serial minus parallel under 50 us: drop. Over 100 us: also consider adding up on the CPU, as `M4DX_TS_MODE=cpu` does for timestamps, which removes three encoders |
| `descread` (build it for x86_64) | Price of reading a descriptor back | Under 40 ns per slot through Rosetta: drop |

### Results (M2 Pro 16-core GPU, macOS 27.2.1, 2026-12-24; `bench/results/m2pro-2026-12-24-*.csv`)

| Program | Result | What it means |
|---|---|---|
| `queryops`, 267 queries | one thread 246 us per kernel, one thread per query 1.9 us (empty encoder subtracted) | 0.46 us per step. 487 steps (Returnal's median) are 0.22 ms per frame in which nothing else on the queue runs. 7,800 queries would be about 7 ms |
| `vfetch`, dynamic / fixed stride | `full` 1.18 (grid), 1.22 (culled), 1.65 (each vertex used once). `pos`, `ue` and `packed` 0.99-1.02 | Only wide layouts pay: 0.10-0.17 ms per million vertices with `full`. Unreal's shaders read 1-2 attributes (58 of 60 samples), so Returnal gains nothing. HZD's read 4.4 on average and up to 10 (60 samples), but their formats aren't known: packed formats cost little |
| `descread`, x86_64 through Rosetta, one slot | both words 151 ns, only the ID word 77 ns, cached memory 17 ns | Reading the ID first halves the cost, a cached copy saves about 90 %. The cost grows with the number of slots (8 slots: 1297, 610 and 21 ns) |

## Dropped

| Idea | Why |
|---|---|
| Table constant buffers as root buffers | 6 us per HZD frame, and it would cost 1.0-1.6 ms of CPU |
| Residency commit in the background | The buffer in question is used in the frame that creates it, so the submit path waits anyway |
| Higher priority for the game's main thread | Wine 11 already raises the first thread of a process |
| Fewer wineserver calls in SetEventOnCompletion | At most 0.05 ms of CPU, and the larger half would break apps that close the event early |
| Handing over GPU signals differently | A model gives 53 instead of 64 shared signals, and the next Wait flushes them anyway |
| Merging Returnal's light passes | Can't be proven safe from the bytecode |
| Typed buffers as raw loads | Up to 4 % fewer instructions, and it needs a descriptor change |
| Half precision for HZD's lighting shaders | 0-0.15 ms, small picture differences, weak evidence that thread count matters |

## Notes for later work

- Call `metal-tt` with `-platform_version macos 27.2 27.2`. With 26.0 as the minimum it reads dynamic-stride vertices byte by byte on Apple9 and later
  too, which the driver doesn't do. With 27.2 it matched the M5 Max driver's code size in all six cases tried (3 shaders, fixed and dynamic stride).
- A malformed `!air.compile_options` node in DXIL crashes MSC (exit 139). In a game that would end the process.
- `gpu_span` in stats.rs loses time when async compute runs (HZD: about 5 ms per frame below the Metal trace). Compare arms by fps or traces.
- ExecuteIndirect dispatches have no line in the pass log. Returnal has about 94 of them per frame.
