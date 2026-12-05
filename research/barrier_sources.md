# Where M4DX's barriers come from, and what an exact tracker saves (HZD, 2026-12-05)

Machine: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**. Capture `hzd3` (60 frames, wire v27), replayed with
`m4dx-replay`, main 239422e (#187 ECL-idle skip and #188 clear folding merged). Per-frame numbers are medians over
frames 10–50 of an `M4DX_PASSLOG` run (`tools/replay/passlog.py`).

**Short answer: an exact tracker removes a third of M4DX's barriers but saves no measurable GPU time (−0.4 %, within
noise).** The barriers it removes wait on work that is already finished. Every barrier that is left waits for the
encoder right before it, or for earlier command lists. That is the dependency chain HZD's own barriers describe. M4DX
doesn't add it. A per-resource tracker can't shorten it, and neither can MTLFence waits.

## What M4DX emits per frame (main 239422e)

| | per frame |
|---|---|
| D3D12 barrier entries | 925 (187 UAV/aliasing, ~740 transitions) |
| queue (consumer) barriers at encoder start, `Q` | 229 |
| in-pass queue barriers, `q` | 9 |
| producer barriers at encoder end, `P` | 187 |
| full barriers of copies / M4DX's own passes, `I` | 33 |
| ECL barrier command buffers, `X` (after #187) | 8.5 |
| render / compute encoders | 146 / 47 |

The 925 entries collapse into the barriers above because consecutive entries merge into one pending barrier. Each
entry only ORs its stages in.

### D3D12 barrier entries by hazard, when a submit-level view is allowed (all lists of the frame visible)

| kind | entries | real hazard? |
|---|---|---|
| UAV / aliasing (`pResource` dropped on the wire, so "any resource") | 187 | yes: every UAV barrier follows a dispatch or pass that may write |
| RENDER_TARGET or DEPTH_WRITE → x with no write to the resource since the last full barrier | 188 | **no**. Mostly 3 resources × ~40 subresources `RT→UAV` per frame, plus `RT→SRV` of targets not drawn to |
| UAV → SRV / VCB / copy source | ~185 | yes (unknown writer: bindless UAV) |
| RT → SRV after a pass wrote the target | 124 | yes (RAW) |
| SRV → RT (write after read) | ~90 | yes, except the ~7 with no encoder since the read state began |
| COMMON involved | 46 | treated as yes |
| read → read | 11 | **no** |

About 200 entries per frame are provably unneeded. They almost never stand alone, though: per merged queue barrier,
only ~2 per frame consist of unneeded entries only. Most share a barrier with a real `RT→SRV` or UAV entry.

### Queue barriers by the entries that produced them

| queue barrier made of | per frame |
|---|---|
| UAV barriers only | 77 |
| `RT→SRV` (real RAW), alone or with `SRV→RT` | 82 |
| UAV→SRV + UAV barrier | 21 |
| no D3D12 entry: list start (`Q 2 2`), M4DX's own passes, render-target reuse | 16 |
| other mixes | ~30 |

## The tracker (`M4DX_BARRIER_TRACK=1`, branch `barrier-track`, not proposed for merge)

It works per command list at Close, in `Sync` (`queue.rs`, `struct Track`). Encoders are numbered. For each pair of
classes (compute, geometry, fragment) it keeps:
- `g[p][c]`, how far producer barriers have already ordered all later work;
- `w[p][c]`, the same for the open encoder;
- `need[p][c]`, the latest encoder the pending barrier must wait for. This comes from the D3D12 entries: last pass
  that had an RT/DSV attached; all earlier work for UAV, COMMON and unknown writers; the encoders since the resource
  became read-only for write-after-read; nothing for read → read.

A start-of-encoder queue barrier is skipped when `need <= w`. A producer barrier is skipped when the encoder waited
for nothing beyond `g`. Work of earlier lists is never assumed to be ordered. Copies and M4DX's own passes count as
full barriers. Barriers inside an open encoder (`app_continue`, in-pass) are kept unchanged. Unit tests:
`queue::track_tests` (5, including HZD's dispatch → UAV→VCB → draw case from #87).

Result on hzd3:
- Queue barriers 229 → 162 and producer barriers 187 → 111 per frame (−142, −34 %).
- Encoders unchanged.
- No "fence value never reached", no validation errors.
- Images: worst 0.0034 % pixels changed against main, the same as main against main (0.005 %).
- vkd3d-proton suite on m4dx-test-a1: 563/599 with the flag on and 563/599 with it off, identical per test. The
  baseline `m166-off` is 561 raw / 563 with flakes; the two differences are the flaky `test_sdk_configuration_*`
  timeouts.

### Timing (ABBA, `--no-images`, 18 rounds in 2 batches; GPU busy per frame, mean over frames 1–59)

| config | median GPU busy | paired vs main, median [IQR] | median bridge_ms | encoders / frame |
|---|---|---|---|---|
| main 239422e | 6.343 ms | — | 3.29 | 146 R + 47 C |
| tracker built, flag off | 6.382 ms | −0.61 % [−1.98, +2.40] | 3.27 | same |
| `M4DX_BARRIER_TRACK=1` | 6.318 ms | **−0.77 % [−3.91, +0.52]** | 3.28 | same |
| `M4DX_BARRIER_TRACK=q` (queue barriers only, batch 1, n=8) | 6.354 ms | −4.0 % [−6.5, +2.7] (batch 1 alone was noisy) | — | same |

The flag-off build differs from main by as much as the tracker does, so the difference is noise. The pgrep check found
only another agent's shell wrapper, with no vkd3d process running. (A single image run showed −25 %. Image runs are not
timing runs: main against main differs by 10 % between two image runs.)

## Why removing them saves nothing

1. **The skipped queue barriers wait on finished work.** 61 of the 67 skipped per frame are at the start of render
   passes right after an encoder that ended with a producer barrier. That producer barrier already made the pass wait
   for everything before it, so the queue barrier was a no-op on the GPU timeline.
2. **Every barrier left waits for the encoder right before it.** With the tracker logging, for each kept queue
   barrier, the latest encoder it has to wait for (`Q ... k= need=`):

   | latest encoder the kept barrier needs | per frame |
   |---|---|
   | the previous encoder (k−1) | 128 (68 compute, 59 render) |
   | work of earlier lists | 34 (12 list starts, 22 others) |
   | an encoder 2 or more back | **0** |

   Metal 4 queue barriers wait for *all* earlier work in the given stages, not for one resource's writer. That would
   cost something only if a barrier's real producer were further back than the previous encoder. In HZD it never is.
   The frame is a strict chain: dispatch → UAV barrier → dispatch, pass → RT→SRV → pass. MTLFence waits
   (`updateFence`/`waitForFence` per producer) wouldn't help either, since the producer is always the adjacent encoder.
3. The skipped producer barriers let later encoders overlap the one that skipped it. But the next encoder almost always
   takes its own queue barrier on that same encoder, as point 2 shows.

So the ~24 % that `M4DX_BARRIERS=none` saves is the cost of the dependencies HZD itself declares, not of anything M4DX
adds on top. Cheaper barriers won't come from finding which ones are redundant. They might come from:
- **Barrier cost itself.** Most of the 162 queue and 111 producer barriers use Device visibility. Whether a producer
  barrier with Device visibility followed by a consumer barrier with None is enough is untested.
- **UAV barriers with an unknown resource.** 77 queue barriers per frame are UAV-only. Knowing that two consecutive
  dispatches touch disjoint UAVs would need per-dispatch UAV sets: root descriptors, descriptor-table ranges, shader
  reflection. HZD is mostly bindless, so that is a large project with an unknown hit rate.
- **The 34 list-start waits.** These could be decided at submit time against the previous list's last writes, if the
  previous list is in the same ExecuteCommandLists call. That is the "step 2" of NOTES.md's P5 plan. At most a few
  barriers per frame wait on anything still running.

## Merging same-attachment passes

passlog counts 14 consecutive same-attachment render-pass pairs per frame on main. They are separated by:
- a barrier plus a compute encoder: 8 (can't merge without moving the dispatch);
- a barrier plus a list boundary: 3.4 (separate command buffers: suspend/resume across lists);
- a barrier the pass must end for: 2 (Fragment → Vertex/geometry, which Metal doesn't honour inside one render
  encoder; `bench/fvbarrier.m`);
- nothing: 1.

The tracker changes none of these. What's left is at most ~1 split per frame, about 10–44 µs on the M5 Max, so it was
not implemented.

## Reproduce

`M4DX_PASSLOG=log M4DX_BARRIER_TRACK=1 m4dx-replay hzd3 out --no-images`: skipped barriers appear as `Q-` / `P-` lines,
and kept ones carry `k=` / `need=`. Reference read: vkd3d-proton's
`vk_access_and_stage_flags_from_d3d12_resource_state` (`libs/vkd3d/command.c`, LGPL). It maps states to stages the way
M4DX's `state_stages` does. No code was copied.
