<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Resource-scoped waits for needed transitions: the writer is almost always the previous encoder (2026-12-06)

Question (research/barrier_ceiling.md §4): dropping HZD's *needed* transitions is worth −14.6 % GPU busy on hzd4
in a drop oracle. Each one becomes a queue barrier that waits for all earlier work in its stages (plus a producer
barrier). If the encoder that wrote the resource is usually several encoders back, with unrelated work in
between, a fence from the writer (`updateFence`/`waitForFence`, like #220's ring) would let that unrelated work
overlap and keep the ordering. Step 1 of the plan was a census of the writer's distance. This is it. **The
writer is almost always the immediately previous encoder, so there is nothing for fences to gain. No
`M4DX_RES_WAITS` prototype was built.**

All numbers: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**. `m4dx-replay --uav-barriers --no-images`,
frames 20–39, medians per frame, main c5a7110 + the barrier-ceiling diagnostic, `M4DX_RR_NARROW=1
M4DX_TS_MODE=cpu M4DX_BARRIER_CENSUS=1 M4DX_CENSUS_ACCESS=1`.

## Method

Branch `res-waits-census` (diagnostic, not proposed for merge) is `barrier-ceiling-diag` merged with main c5a7110,
plus one passlog line: with `M4DX_CENSUS_ACCESS=1`, every command the census resolves writes `Nx <op> w:<keys>
r:<keys>`, the resources it may write and access (`needed.rs` `Access`: attachments, UAV writes, copy/clear
destinations; SRV/CBV/UAV bindings through `uavres.rs`, vertex/index buffers, copy sources).

`tools/replay/writer_census.py LOG [A-B]` replays the passlog per queue and ExecuteCommandLists call:

- A *needed transition* is one whose `Nf t` flush (barrier_ceiling.md) happened because the next command
  accesses its resource. There are 219 per frame (the other held transitions flushed with them are not needed
  at that point).
- Its *dependency* is the encoder that last wrote the resource in the same call on that queue. When the consumer
  writes the resource, it is also every encoder that read it since. A command belongs to the encoder whose
  opening line (`R`/`K`/`C`/`I`) follows it, or else to the open encoder. A writer before an internal encoder
  or a full-barrier copy counts as already ordered. So does a writer in an earlier call, because the
  ExecuteCommandLists barrier orders it.
- Per *consumer encoder*, the nearest dependency over all its needed transitions decides what a fence could do:
  - **same encoder**: the writer is the consumer's own encoder (dispatch → dispatch, or inside a pass), so this is
    an encoder barrier.
  - **adjacent**: no encoder of the writer's kind between writer and consumer. A queue barrier in the writer's
    stages then waits for nothing but the writer, so a fence waits for the same thing.
  - **far**: same-kind work between. Only these could gain.

## Census (hzd4; hzd3 gives the same numbers to ±1)

Per needed transition (219 per frame):

| dependency | per frame |
|---|---|
| previous encoder (distance 1) | 133 |
| 2 encoders back | 18 |
| 3–4 / 5–9 / 10+ back | 7 / 9 / 9 |
| same encoder | 31 |
| ordered already (earlier call, or a full barrier between) | 5 + 7 |
| … with no encoder of the writer's kind between | 137 |
| … with same-kind work between | 39 (38 render → render) |

Writer → consumer kinds: render → render 145, compute → render 19, render → compute 4, others ≤ 3 each.

Per consumer encoder (127 per frame have needed transitions, of ~213 encoders: 161 render, 26 dispatch, 7 copy,
19 internal):

| nearest dependency | encoders per frame |
|---|---|
| **adjacent** (previous encoder of the writer's kind) | **95** (75 %) |
| same encoder | 17 (13 %) |
| **far** | **15** (12 %), all render → render |
| … of which also wait for render-target write order (`WHY_RT`, an attachment an earlier pass wrote) | 10 |
| … of which also have a needed UAV barrier | 1 |

The 15 far encoders are small. The median distance is 2 encoders, with 1 draw between and 1 draw in the
consumer: ping-pong chains of one-draw passes (downsample/blur style, two targets alternating), plus one
38-encoder gap per frame. The work a fence could let them overlap is a single full-screen draw of a pass that
completes before the consumer's fragment work anyway, because render passes finish in order on the fragment side
with at most two in flight (bench/fencebench.m, research/enc_fence.md). 10 of the 15 keep a barrier for
render-target write order anyway.

## Why there's nothing to gain, and where the −14.6 % is

- Upper bound for fences: if the 15 far encoders were worth a proportional share of the needed-transition
  oracle, that is 15/127 × 14.6 % ≈ 1.7 %. Only 5 of them would actually lose their barrier (the others keep the
  render-target-order one), which is ≈ 0.6 %. And #220 measured a fence wait/update at about the cost of a queue
  barrier. That is below the 2 % bar and below what a timing A/B on this machine can resolve. So no prototype.
- The oracle's −14.6 % comes from the 95 adjacent dependencies and the 17 same-encoder ones. The consumer pass
  really reads what the immediately previous pass wrote (RT → SRV, the G-buffer → lighting → post chain). Dropping
  the barrier lets the consumer start while the writer is still draining, which is wrong. Neither a fence nor
  a narrower queue barrier can recover that overlap. Only reordering independent work into the gap could, and
  in HZD's frame there is little independent work at those points: the median far gap is one draw.
- What is left of this class:
  - **Waiting later inside the consumer pass.** The first draws of a consumer often don't read the
    transitioned resource, so the wait could move to the first draw that does (in-pass `q`). The
    needed-only diagnostic already does this, and barrier_ceiling.md measured its whole ceiling at ~1.4 %.
  - **Producer barriers.** Rank 2 in barrier_ceiling.md §3: P/p of every class is −2.2 %. A consumer that took
    a needed transition hands the wait to every later encoder. With the writer known to be adjacent, later
    encoders that don't read the resource don't need it. That is the "same table without fences" variant of
    §4, worth at most ~2 % with the per-command resolution cost the ceiling measured (+27 % CPU span in the
    diagnostic).

Nothing here defers barriers across list boundaries, so the streak issue in barrier_ceiling.md (pass carry,
held depth transitions) doesn't arise.

## Reproducing

```
git worktree add ../rwc origin/res-waits-census && cd ../rwc && tools/build.sh
M4DX_RR_NARROW=1 M4DX_TS_MODE=cpu M4DX_BARRIER_CENSUS=1 M4DX_CENSUS_ACCESS=1 M4DX_PASSLOG=c4.pl \
  src/unix/target/x86_64-apple-darwin/release/m4dx-replay hzd4 out --uav-barriers --no-images
tools/replay/writer_census.py c4.pl 20-39     # (the tool is on main; the Nx lines need the diagnostic branch)
```
