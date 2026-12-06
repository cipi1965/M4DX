<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Oracles: which lever limits the replay (barriers, command buffers, encoders) (2026-12-06)

Question: our GPU work is at parity with D3DMetal; the gap is GPU idle and less overlap. Before more barrier work,
how much does each lever give at most? Each oracle removes one thing outright (rendering is wrong on purpose) and
measures what is left.

All numbers: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**. Capture hzd4 (wire v29), `m4dx-replay
--uav-barriers`, main 3dbc920 with `M4DX_UAV_TRACK=1 M4DX_LIST_CARRY=1 M4DX_PRODUCER_NARROW=1
M4DX_QUEUE_THREADS=2` (= "base"; the default flip had not landed). Other agents' vkd3d runs were active during the
measurements (3 processes during the A/B, 5–11 during the traces).

**The replay lacks live pacing.** It has no game threads polling fences, no Present back-pressure and no vsync;
Present waits for every queue, so frames never overlap; the CPU waits only for fence values the app read. Live HZD
on the M5 Max is limited by pacing near vsync. Read these as ceilings of the replay's frame, not as fps.

## The oracle switches (local diagnostic build, not in git)

Three env switches, default off, in a local build only (patch kept outside the repo; the user approved
barrier-removing builds for this diagnostic and only in a private worktree). None of them is on any branch.

| switch | what it removes |
|---|---|
| `M4DX_DIAG_NO_BARRIERS=1` | Every queue and encoder barrier M4DX emits (Sync, ECL and tail barriers, producer/consumer, in-pass and continuation encoder barriers, timestamp-resolve barriers and MTLFence update/wait), and the GPU `waitForEvent` of `ID3D12CommandQueue::Wait`. Encoders and command buffers stay exactly as in base (240 vs 241 encoders per frame). Unlike `M4DX_BARRIERS=none`, it does not change the encoding rules (list carry, tails, pass carry stay on). |
| `M4DX_DIAG_ONE_CB=1` | A queue keeps one command buffer open and encodes every submission into it; signals are held. Present commits it (one commit per queue per frame: copy, compute, direct = 3), then the held signals. The replay skips its CPU fence waits (`FENCE_GET`/`FENCE_WAIT`), which would otherwise wait on held signals. Parallel chunk encoding (`M4DX_QUEUE_THREADS`) is off with it. Normal barriers. |
| `M4DX_DIAG_MERGE_ALL=1` | Barriers never end a render pass: a barrier inside a pass, a transition of a carried pass's attachment, `hold_uav`, `in_pass_due`, carried-fragment-UAV and adopt_carry's UAV check all keep the pass open. Adjacent passes with identical attachments that only barriers or list boundaries separate become one encoder. Passes separated by a dispatch, copy or clear stay separate (merging those would mean reordering work). |

Smoke runs: no GPU errors, no "fence value never reached", every A/B run rc 0.

## Results

### A/B: span and busy (no Instruments)

ABBA rotation of all six arms, 8 rounds, `--no-images`, frames 5–59, median of per-run medians [min–max of the
runs]. *busy* here is the replay's union of commit intervals (`frames.csv`): with one commit per queue it equals the
span and says nothing about idle inside the command buffer (see the trace table for real busy).

| arm | GPU span ms | span vs base | replay busy ms | busy vs base | CPU ms | commits/frame |
|---|---|---|---|---|---|---|
| base | **9.676** [9.287–10.171] | | 5.421 [5.352–5.467] | | 9.83 | 27 |
| 1. no barriers | 8.468 [7.883–9.688] | −12.5 % | **3.823** [3.729–4.209] | **−29.5 %** | 8.75 | 28 |
| 2. one CB per frame | 6.256 [6.075–6.404] | **−35.4 %** | (= span) | | 12.11 | 3 |
| 3. merge all passes | 9.897 [9.442–10.114] | +2.3 % | 5.425 [5.244–5.528] | +0.1 % | 10.08 | 23 |
| 1+2 | **3.396** [3.186–3.541] | **−64.9 %** | (= span) | | 9.34 | 3 |
| 1+3 | 8.756 [7.850–9.076] | −9.5 % | 3.760 [3.543–4.738] | −30.6 % | 9.01 | 24 |
| native arm64 (research/arm64.md, hzd3, not redone) | | −14 % | | 0 % | −41 % | |

### Metal System Trace (deferred), cut at the replay's frames

One trace per arm, `tools/trace/replay_frames.py` (this PR: lines the trace up with the replay's `gpu.csv` and
cuts frames at the replay's own commits, so idle between frames is apart). Medians per frame over frames 5–59.
Instruments induced **different GPU performance states** in each trace, so compare ratios (bottom block) across
arms, not milliseconds. Tracing slows the replay's CPU (base span 13.6 ms traced vs 9.7 ms untraced).

| per frame | base | 1. no barriers | 2. one CB | 3. merge all | 1+2 | 1+3 |
|---|---|---|---|---|---|---|
| GPU perf state | Med 38 / Max 34 / Min 28 % | Med 56 / Min 44 % | Max 99 % | Max 44 / Min 35 / Med 21 % | **Min 100 %** | Med 65 / Max 35 % |
| span ms | 13.554 | 11.646 | 7.861 | 15.576 | 5.747 | 16.003 |
| GPU busy ms (union of channels) | 5.646 | 4.247 | 4.627 | 5.129 | 5.497 | 3.385 |
| idle in the span ms | 7.649 | 7.124 | 3.131 | 9.651 | 0.179 | 12.332 |
| ... cpu-late: mid-frame | 7.081 | 5.503 | 0.059 | 7.199 | 0 | 10.177 |
| ... cpu-late: in driver | 0.090 | 0.091 | 1.668 | 0.138 | 0 | 0.519 |
| ... queued: unattributed kick (per-commit; #222: timestamp resolves) | 1.347 | 0.789 | 0.142 | 1.804 | 0.085 | 0.253 |
| ... queued: command-buffer boundary | 0.066 | 0.159 | 0.350 | 0.199 | 0.002 | 0.075 |
| ... queued: encoder boundary | 0.127 | 0.132 | 0.298 | 0.380 | 0.174 | 1.069 |
| ... queued: same encoder | 0.003 | 0 | 0.289 | 0.125 | 0 | 0 |
| ... queued: submitted just before idle | 0.230 | 0.396 | 0.278 | 0.308 | 0 | 0.754 |
| between frames (Present wait + parsing; outside the span) | 0.618 | 0.351 | 15.966 | 0.534 | 6.998 | 0.475 |
| V / F / C channel ms | 1.80 / 2.98 / 1.45 | 2.80 / 5.35 / 1.94 | 1.49 / 2.51 / 1.18 | 1.66 / 2.69 / 1.37 | 3.75 / 9.81 / 2.83 | 1.91 / 3.37 / 1.38 |
| hidden by overlap (% of channel sum) | 9.9 % | 57.6 % | 10.4 % | 10.2 % | **67.6 %** | 50.0 % |
| V & F at once ms | 0.315 | 1.772 | 0.253 | 0.338 | 2.436 | 0.941 |
| compute alongside V/F ms | 0.145 | 0.889 | 0.132 | 0.139 | 1.776 | 0.630 |
| ... from the same command buffer ms | 0.135 | **0.804** | 0.135 | 0.136 | **1.811**¹ | 0.622 |
| command buffers / commits | 27 / 27 | 27 / 27 | 3 / 3 | 24 / 24 | 3 / 3 | 24 / 24 |
| encoders (render + compute) | 241 (160 + 81) | 240 (160 + 80) | 221 (161 + 60) | 239 (158 + 81) | 221 (160 + 61) | 239 (158 + 81) |
| **ratios (clock-independent)** | | | | | | |
| busy / span | 42 % | 36 % | 59 % | 33 % | **96 %** | 21 % |
| V & F at once / min(V, F) | 17 % | 63 % | 17 % | 20 % | 65 % | 49 % |
| compute alongside V/F / compute | 10 % | 46 % | 11 % | 10 % | 63 % | 46 % |
| ... same command buffer / compute | 9 % | 41 % | 11 % | 10 % | 64 % | 45 % |

¹ "compute alongside V/F" is `summary`'s median of per-frame overlap; the same-command-buffer split is
`concurrency`'s mean over the frames (its total: 0.162 / 1.121 / 0.136 / 0.159 / 1.936 / 0.675 ms). They differ
slightly; the split can exceed the median.

Reference: D3DMetal ran 1.493 ms/frame of compute alongside V/F from the same command buffer on s2's GPU-bound
M2 Pro (research/overlap2.md) and 0.356 ms (17 % of its compute time) live on this M5 Max (research/async_compute.md).

## What each lever is worth

1. **Barriers: the biggest GPU-side ceiling.**
   - Fed with the whole frame at once (one CB), the frame takes 6.26 ms with our barriers and **3.40 ms without
     (−46 %)**. In the normal replay, GPU busy drops **−30 %** (5.42 → 3.82 ms), but the span only −12.5 %, because
     the replay's span is held by the CPU feed (next point).
   - The overlap D3DMetal has appears as soon as the barriers go: hidden by overlap 10 → 58 % of channel time,
     V&F at once 17 → 63 % of min(V, F), compute alongside V/F 10 → 46 % of compute time, almost all of it **in the
     same command buffer** (0.135 → 0.804 ms; 1.81 ms with one CB, at the Minimum clock state). That is D3DMetal's
     M2 Pro level (1.49 ms) and well above its M5 Max live share (17 %). So the missing overlap is ordering that
     our barriers impose, not queues or command-buffer structure. Without barriers, one CB keeps the GPU 96 % busy
     within the frame.
   - With barriers, a fed GPU still idles 40 % of the frame (one-CB trace: 3.1 of 7.9 ms; 1.7 ms waiting for the
     driver to process the big CB's segments, 1.2 ms queued at encoder/CB boundaries and behind dependencies);
     without them 3 % (that trace ran at the Minimum clock state, where the driver keeps ahead of the GPU).
2. **Command buffers: large in the replay, but mostly the CPU feed, not the CB count.**
   - One CB per frame cuts the span 35 % (9.68 → 6.26 ms). In base, 93 % of the idle inside the frame is
     *cpu-late: mid-frame*: the next work reached Metal after the GPU had gone idle (the queue thread encodes just
     in time, and the CPU waits on fence values the app polled). One CB makes the whole frame available at once,
     which removes that idle; live, a CPU that runs ahead of the GPU does the same, which the replay can't show.
   - What CB *count* itself costs on the GPU is the per-commit work: the "unattributed kick" idle (timestamp
     resolves, one per command buffer, #222) 1.35 → 0.14 ms and CB-boundary idle 0.07 ms per frame (traced,
     slowed clocks), so about 1.3 ms/frame at most here. One huge CB adds its own idle: 1.67 ms/frame of
     *cpu-late: in driver*, the GPU waiting for the driver to process the CB's segments.
   - 20 compute encoders per frame disappear with it (81 → 61): ECL-barrier and resolve encoders exist per CB.
3. **Encoder count (pass merging): no ceiling without reordering.** Merging every adjacent same-attachment pass
   regardless of barriers removes 2 of 160 render encoders per frame and changes neither span (+2.3 %, within the
   run-to-run range) nor busy (+0.1 %); on top of no barriers it adds nothing either (1+3 ≈ 1). The existing pass
   carry and in-pass barriers already merge what barriers alone split; the remaining same-attachment neighbours are
   separated by dispatches, copies and clears (research/barrier_sources.md: 8 of 14 by a compute encoder). Encoder
   boundaries cost 0.13 ms/frame of queued idle in base.
4. **Combinations.** 1+2 is the frame's GPU work with full overlap and no CPU waits: **3.40 ms, −65 %**. Barriers
   and CB/feed are roughly independent (−46 % and −35 % compose to −65 %). 1+3 ≈ 1.
5. **Native arm64** (research/arm64.md, not redone): −14 % span with GPU busy unchanged, through a faster CPU
   feed. It is the same lever as the CPU-feed part of point 2, priced at a realistic size.

## Conclusion

Ranking by ceiling on this replay: **barriers** (−46 % of a fed frame, −30 % GPU busy, and all of the missing
compute/render overlap) **> CPU feed / command buffers** (−35 % span, but mostly the replay's just-in-time CPU feed;
the GPU-side per-CB cost is ≤ ~1.3 ms/frame, mostly the per-CB timestamp resolve) **> encoder count** (~0).

For the other agents: barrier narrowing (per-resource UAV barriers, render deps, encoder fences) is on the lever
with the largest ceiling, and the overlap metric to watch is "compute alongside V/F, same command buffer". Pass
merging without moving dispatches can stop. Fewer commits per frame is worth it only through the per-commit
resolve/kick cost; the rest of the one-CB gain is CPU feed, which live pacing (fence polling, Present back-pressure,
frames overlapping) changes and which this replay cannot price. A live A/B on a GPU-bound machine (s2's M2 Pro)
remains the judge.

## Reproducing

```
# base (add M4DX_DIAG_* to the environment of a local diagnostic build for the oracle arms)
M4DX_UAV_TRACK=1 M4DX_LIST_CARRY=1 M4DX_PRODUCER_NARROW=1 M4DX_QUEUE_THREADS=2 \
  m4dx-replay <hzd4> out --no-images --uav-barriers
xcrun xctrace record --template 'Metal System Trace' --no-prompt --output t.trace \
  --env M4DX_UAV_TRACK=1 ... --launch -- m4dx-replay <hzd4> out --no-images --uav-barriers
tools/trace/replay_frames.py t.trace out [--first 5] [--json] [--cache DIR]
```
