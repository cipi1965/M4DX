<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# The necessary-barrier ceiling on hzd4 (2026-12-06)

Question: research/oracles.md showed that dropping *all* barriers cuts GPU busy ~30 % on the hzd4 replay and
brings back the compute/render overlap D3DMetal has. How much of that is reachable without breaking
anything, i.e. by dropping only barriers that order nothing? And what keeps the rest?

All numbers: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**. Capture hzd4, `m4dx-replay --uav-barriers`,
frames 20–39 for censuses, frames 5–59 for timing, defaults of main ff829cd (#245 merged), no vkd3d or other
replay running in any timing round.

**Short answer: of 621 Metal barriers per frame, 33 (5 %) are provably unnecessary where they are. Holding
D3D12 barriers back until a command actually depends on them lowers GPU busy by about 1.4 % (clock-matched
rounds; −1.5 % over all rounds) and costs +27 % CPU span. The 30 % lives in barriers that are needed:
dropping just the needed transitions is worth −15 %. They cost so much because a Metal queue barrier waits
for every earlier command in its stages, not for the one encoder that wrote the resource.**

## Method

Diagnostic code on branch `barrier-ceiling-diag` (c8cb2c9, not proposed for merge; off by default):

- `M4DX_BARRIER_CENSUS=1` (with `M4DX_PASSLOG`): every Metal barrier M4DX issues gets an `M <site> <after>
  <before> <origin bits>` passlog line. Sync tracks, per pending slot, where each part of it came from: D3D12
  UAV barrier, transition, aliasing; M4DX's own work (copies, clears, resolves, internal passes, timestamp
  resolves); the list-start rule; the render-target write-order rule; the ExecuteCommandLists barrier. A
  shadow of the next point classifies each D3D12 barrier as *needed* or *not needed (yet)*.
- `M4DX_DIAG_NEEDED_ONLY=1`: D3D12 transitions and UAV barriers are held back. Each command after them is
  checked against what they order, with the resources it may access resolved like #239/#219 do
  (`uavres.rs`: root descriptors, descriptor tables in the shader-visible heap, vertex/index buffers,
  attachments, copy/clear/resolve operands; CBVs added; SM 4/5 shaders via #245's RDEF bindings). The held
  barriers are recorded, in order, right before the first command that
  - accesses a resource a held transition names (`t`),
  - accesses something written through a UAV since the last recorded UAV barrier, or writes something
    accessed through one, while a UAV barrier is held (`u`),
  - touches a resource placed in a heap another resource used since the last recorded NULL barrier (`m`):
    hzd4 is wire v29, where aliasing barriers look like UAV barriers (`--uav-barriers` turns both into UAV
    barriers), so any NULL barrier may be an aliasing barrier,
  - may access anything (`a`: unresolved bindings, ExecuteIndirect, predication, stream output, emulated
    stages, unknown commands), or follows unknown UAV accesses (`d`), or is another barrier (`o`),
  - or at the end of the list (`l`).
  A UAV barrier with no UAV access since the last one orders nothing and is dropped.
- `tools/replay/barrier_ceiling.py LOG [A-B]` (this PR) turns either passlog into the tables below.

## 1. Census: what M4DX issues per frame, and why (defaults, `M4DX_BARRIER_CENSUS=1`)

Medians per frame. *needed*: a D3D12 barrier the next command depends on (resolved resources). *UNNEEDED*:
only D3D12 barriers no command needed at this point (provably unnecessary there). Multi-origin barriers count
under the first class of the row order.

| site | needed | unknown | internal | rt-order | list-start | UNNEEDED | total |
|---|---|---|---|---|---|---|---|
| Q queue barrier at an encoder's start | 188 | 5 | 2 | 13 | 0 | 10 | 218 |
| P producer barrier at an encoder's end | 145 | 3 | 2 | 13 | 0 | 1 | 164 |
| e encoder barrier between dispatches | 51 | 0 | 0 | 0 | 0 | 8 | 59 |
| v / p deferred geometry wait at a draw / its producer | 45 / 37 | 0 | 0 | 0 | 8 / 4 | 0 | 53 / 41 |
| q / qc / qe inside a (continued) pass | 3 | 0 | 0 | 0 | 0 | 14 | 17 |
| I / Tc internal encoders, copy after dispatches | 0 | 0 | 36 | 0 | 0 | 0 | 36 |
| ts timestamp resolves | 0 | 0 | 25 | 0 | 0 | 0 | 25 |
| X ExecuteCommandLists barrier | 0 | 0 | 9 | 0 | 0 | 0 | 9 |
| **all** | **469** | **8** | **73** | **26** | **12** | **33** | **621** |

D3D12 barrier records per frame: 187 NULL (UAV or aliasing) + 738 transitions. Where the held ones were
recorded (needed-only mode, records / groups): transition hit `t` 402 / 147, UAV hit `u` 45 / 23, possible
aliasing `m` 268 / 74, list end `l` 208 / 19, unknown `a`/`d` 0 (every command's resources resolve on hzd4
once SM 4/5 RDEF bindings are read; with PSV0 only, ~97 draws per frame were unknown). 2 UAV barriers per
frame order nothing. The 208 records held to a list end are mostly the RT→UAV transitions of 3 resources ×
~40 subresources that research/barrier_sources.md found; recording them at the list end costs a tail barrier
instead of nothing.

The needed-only arm issues 604 Metal barriers per frame instead of 621: the 33 unneeded ones go, a few
reappear later where a command needs them (in-pass q/qc/qe: 3 needed + 14 unneeded → 11 needed + 6 unknown; Q 218 → 209, e 59 → 51).

## 2. The ceiling: needed-only vs defaults

Images (`compare.py`, needed-only vs off): worst 0.0050 % of pixels changed; off vs off 0.0015–0.0038 %.
Identical within the replay's own noise. No "fence value never reached", no GPU errors.

Timing, ABBA 8 rounds, `--no-images`, `M4DX_STATS=1 M4DX_STATS_GPUFREQ=1`:

| arm | GPU busy ms, median [range] | span ms | CPU ms | GPU MHz per round |
|---|---|---|---|---|
| defaults | 5.266 [5.129–5.324] | 8.607 | 8.74 | 1606–1620 |
| needed-only | 5.187 [5.081–7.414] (−1.5 %, 5/8 rounds faster) | 10.950 (+27 %) | 11.12 | 1051–1617 |

Only 3 rounds have clocks within 10 % of each other (the slower CPU feed lets the GPU clock down in the
others); in those the per-round change is −1.4 %, −4.6 %, −0.5 % (median **−1.4 %**). The CPU cost is the
diagnostic's per-command resolution (descriptor reads, handle lookups), not something a real implementation
would need at this scale, but it shows the busy gain doesn't pay for a per-command resolver.

**The correctness-preserving ceiling of dropping barriers is ~1–2 % of GPU busy**, between defaults (0 %)
and the no-barriers oracle (−30 %, research/oracles.md).

### A caveat found on the way: held barriers must not cross list boundaries

The first version handed held barriers to the next list of the same ExecuteCommandLists call (SyncTail) and
dropped them at the call's end. Images then differed by 0.04 % of pixels (vertical streaks in vegetation on
the right half), and two such runs differed from each other by 0.02 %. Bisected: only with depth transitions
held, with or without M4DX_QUEUE_THREADS chunking, also when every command with resources flushed held depth
transitions (so they only moved past state commands and the list boundary), and also when recorded at the
call's end instead of dropped; recording them at every list end fixed it. The root cause was not found (the
carried render pass, `adopt_carry`/`carry_in`, is the main suspect: its barrier rules assume the pending
barrier was recorded at the start of the list). The ceiling above holds barriers within a list only. Anyone
building list-crossing barrier logic on top of pass carry should test depth transitions explicitly.

## 3. Which barrier classes cost GPU time

Class-drop oracles (local patch on the diagnostic branch, not in git, like oracles.md's: drops the Metal
barriers of one class; rendering is wrong on purpose). ABBA, 6 rounds, all arms with the census on (same CPU
cost). Clocks varied a lot; the change is the median per-round change over rounds whose clocks are within 10 %
of the base arm's.

| dropped | GPU busy vs base, clock-matched [range] (rounds) | |
|---|---|---|
| **needed transitions** (Q/P/v/p/q made of transitions a command depends on) | **−14.6 % [−16.5, −11.8] (4)** | 1 |
| producer barriers P/p, every class | −2.2 % [−2.7, −1.6] (3) | 2 |
| needed UAV barriers | −1.7 % [−5.2, +1.1] (4) | 3 |
| M4DX's own (internal, timestamps, ECL) | −1.3 % [−8.6, +3.7] (4) | |
| render-target order + list start | −1.2 % [−1.6, −0.9] (3) | |
| unneeded (at their position) | −0.6 % [−1.5, +7.4] (4) | |
| everything | −27 % (1 matched round; −22 % over all rounds) | |

1. **Needed transitions: about half of the no-barrier gain.** These are HZD's RT→SRV, SRV→RT, UAV→SRV
   chains; the next command really reads what the transition names. They are removable only by ordering
   less *around* them, not by dropping them.
2. **Producer barriers** (`P`: an encoder that took a barrier makes all later work of its kind wait for it).
   They forward one dependency to everything after it.
3. **Needed UAV barriers**, mostly `e` between dependent dispatches (51/frame) and Q on compute encoders.

## 4. Design for the biggest class: resource-scoped waits for transitions

A needed transition of resource R needs the consumer to wait for the *encoder that last wrote R*, nothing
else. Today it becomes a queue barrier (`barrierAfterQueueStages:after beforeStages:before`) that waits for
all earlier work in `after`'s stages, plus a producer barrier that hands the wait to every later encoder of
that kind. Proposal (`M4DX_RES_FENCE`, opt-in):

1. **Writer table.** Per list (and through the SyncTail), resource handle → (encoder index, stages) of the
   last encoder that wrote it, from the access sets the diagnostic already computes (attachments, UAV
   writes, copy/clear destinations). Cheap where it matters: only resources named by transitions need
   entries, and attachments/copies are known without descriptor reads; UAV writers need the dispatch/draw
   resolution #239 already does.
2. **Fence instead of barrier when the writer is not the latest work in those stages.** Each app encoder
   that wrote a resource a later transition names gets an `updateFence:afterEncoderStages:` (one fence per
   encoder from a small ring). A needed transition whose writer is encoder k becomes
   `waitForFence:beforeEncoderStages:` on the consumer, with no queue barrier and no producer barrier, so
   unrelated work in between (other passes, independent dispatches) keeps overlapping. When the writer is
   the immediately preceding encoder in the same stages, keep today's barrier (a fence buys nothing there).
3. **No change for unknown writers** (resource never seen written in this list or tail: queue barrier as
   today), aliasing/NULL barriers, M4DX's own work, Fragment→Vertex inside a pass (Metal doesn't honour it
   in one render encoder; the pass still ends).
4. **First measurement before code:** add the writer's encoder distance to the census (`Nf` → writer index
   per transition) to see how many needed transitions have a writer 2+ encoders back. research/
   barrier_sources.md measured that every *kept queue barrier* waits for the previous encoder, but that was
   per Metal barrier with no resource sets; with resource sets, the dependency of a transition often sits on
   an earlier pass while the previous encoder is unrelated (the oracle's −15 % says the waits cost far more
   than adjacent-encoder chains would). If most writers are adjacent, the design reduces to dropping the
   producer barrier forwarding (rank 2) for transitions whose consumers are known, which is the same table
   without fences.

#220 (ENC_FENCE, render→compute fences) and #221 (RENDER_DEPS) are partial versions of this for one
direction each; the census says the general case (all needed transitions, both kinds) is where the time is.

## Reproducing

```
# diagnostic branch barrier-ceiling-diag, tools/build.sh
M4DX_BARRIER_CENSUS=1 M4DX_PASSLOG=census.pl m4dx-replay hzd4 out --uav-barriers
M4DX_DIAG_NEEDED_ONLY=1 M4DX_PASSLOG=nd.pl m4dx-replay hzd4 out --uav-barriers
tools/replay/barrier_ceiling.py census.pl 20-39
# timing: ABBA of the above without M4DX_PASSLOG, --no-images, M4DX_STATS=1 M4DX_STATS_GPUFREQ=1
```
