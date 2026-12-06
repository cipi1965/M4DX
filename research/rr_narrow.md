<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Vertex work of later passes overlaps earlier fragment work: M4DX_RR_NARROW (2026-12-06)

The live M2 Pro trace (D3DMetal vs main + B2 flags `M4DX_UAV_TRACK=1 M4DX_LIST_CARRY=1 M4DX_PRODUCER_NARROW=1`)
shows "Vertex & Fragment at once" 1.72 vs 0.87 ms/frame and "hidden by overlap" 4.08 vs 1.69 ms/frame.
research/render_deps.md (#221) blamed render->render transitions (RT -> SRV) for ~60 render encoders per frame
starting with a queue barrier on every earlier vertex/fragment stage; research/enc_fence.md (#220) showed that the
next pass's vertex work can run while the previous pass's fragment work drains, if the barrier lets it. This
branch finds where the vertex stages of HZD's render passes actually wait for earlier fragment work and removes
the waits that no draw needs.

All numbers: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**, `m4dx-replay --uav-barriers`, base = main
(192c7d4) + B2 flags, same binary with `M4DX_RR_NARROW=0` (byte-identical paths: the flag-off passlog census
equals main's).

## 1. Census: where vertex stages wait for fragment work (hzd4, frames 20-39, per frame)

`tools/replay/rr_census.py` on an `M4DX_PASSLOG`: a "vertex-on-fragment wait" is a queue barrier in a render
encoder whose 'before' stages include Vertex/Object/Mesh and whose 'after' stages include Fragment.

Transitions out of RENDER_TARGET / DEPTH_WRITE (render -> later work), by their 'after' state:

| after state | per frame | what the base does |
|---|---|---|
| NON_PIXEL_SHADER_RESOURCE (+PIXEL_SHADER_RESOURCE, DEPTH_READ) | 169 | Fragment wait at the next pass; the vertex-side wait is deferred to *any* draw whose vertex-side shaders read SRVs/UAVs (narrow barrier stages, `Sync::draw`) |
| UNORDERED_ACCESS | 140 | same (deferred) |
| PIXEL_SHADER_RESOURCE only | 0 | Fragment only |
| copy states | 7 | full transfer barriers |
| other (COMMON) | 1 | whole pass waits |

So the hypothesis' premise is mostly already true at the pass level: the `Q 800001b 2` barriers #221 counted
(49 per frame) have 'before' = Fragment only; they don't block vertex work. What did block it:

| per frame (hzd4) | base | RR_NARROW |
|---|---|---|
| render encoders (of ~143) whose vertex-side stages wait for earlier fragment work | **59** | **15** |
| deferred geometry waits taken at draws (`v`), all / with Fragment in 'after' | 53 / 48 | 17 / 9 |
| ... of which with Fragment only | 33 | 0 |
| queue barriers at pass start/inside with vertex 'before' and Fragment 'after' (`Q`/`q`) | 20 | 8 |
| render encoders ending with a producer barrier that makes later vertex work wait for their fragment work (`P 1b`) | 20 | 1 |

hzd3 has the same structure: 59 -> 15 encoders, 53 -> 17 `v`, 20 -> 8 `Q`, 19 -> 0 `P 1b`; 0 hits, ~895 misses, 0 unknown.

The three mechanisms:

1. **Deferred geometry waits are global.** A transition RT -> SRV/UAV leaves a vertex-side wait that the next
   draw whose vertex shader reads *any* SRV (instance data, skinning buffers) takes: a Fragment -> Vertex queue
   barrier on all earlier fragment work. Per draw that would have taken one (with the per-resource resolution
   below): **0 read a transitioned resource in their vertex-side stages, ~787 read none of them**, 0 unknown. No
   HZD pass reads a render target it just rendered in a vertex shader; every such wait was unnecessary.
2. **Barriers recorded while the producer pass is still open** are folded back into the pending barrier with
   their geometry part (`Sync::in_pass`: a queue barrier inside the pass can't order its own earlier draws), so
   the *next* pass begins with a Fragment -> Vertex barrier. 16 per frame. The producer pass ends anyway in that
   case (Fragment -> Vertex can't wait inside it), so the wait can stay deferred for the next encoders.
3. **Producer barriers pass vertex waits on as fragment waits.** A render encoder that took a vertex wait ends
   with `barrierAfterStages:<all render stages> beforeQueueStages:<Vertex|Fragment>`: every later vertex stage on
   the queue then waits for this encoder's *fragment* work too. Its vertex stages already waited, so later vertex
   work only needs to wait for those (`p`, like the base's own deferred-wait rule).

The remaining 15 per frame are true dependencies or not render->render: compute -> render (a dispatch writes a
buffer that the next pass's vertex shaders read, `UAV -> VERTEX_AND_CONSTANT_BUFFER`, #221's G-buffer case: `Q`
with Dispatch in 'after', 7 per frame), and UAV barriers (the captures carry no resource) after passes whose
pixel shaders wrote UAVs (`v 800001b` / `v 1b`).

## 2. Design (`M4DX_RR_NARROW=1`, off by default; queue mode with M4DX_LIST_CARRY)

- **Which resources a draw's vertex-side stages read** (`Pipeline::rr_geo`, `RootSig::srv_uav_use`): the SRV and UAV
  bindings of VS/HS/DS/GS (DXIL PSV0; for SM 4/5 bytecode, which HZD uses for 17 of its vertex shaders, the RDEF
  part: `sig::rdef_bindings`) mapped through the root signature to root descriptors or descriptor-table slots, and
  at draw time to resources (`uavres::resolve`: buffer GPU address ranges and texture/view resource IDs back to the
  unix handles barriers name). This is the registry and slot resolution in `uavres.rs` (#219/#239), filled
  while the flag is on (`uavres::registry_on`); the RDEF fallback is `sig::class_bindings_rdef`, used only here. Heap indexing, unbounded or large ranges, a root signature
  other than the pipeline's, unknown descriptors, aliased addresses, stream output and ExecuteIndirect with
  per-command root arguments count as "any resource".
- **Per-resource deferred geometry waits** (`Sync::geo_res`): a transition (resource != 0) whose vertex-side part
  is deferred records (resource, 'after' stages) instead of OR-ing into the global `geo_wait` (at most 64; more
  fall back to the global one). UAV barriers, the list start and held UAV barriers stay global. A draw with
  vertex-side resource reads (`geo_reads`) takes the global wait as before, plus the entries whose resource it may
  read (all of them for "any"); the queue barrier then retires every entry whose 'after' stages it covers. Entries
  travel to the next list of the call in the SyncTail; full barriers clear them.
- **Barriers recorded in the open pass** (`Sync::in_pass`): when the deferred waits recorded since the pass began
  include Fragment, the pass ends (as the base would) without folding them into the pending barrier; they stay
  deferred for the next encoders' draws.
- **Producer split** (`Sync::end`): a render encoder whose producer 'before' stages include vertex-side stages
  (it took a vertex-side wait), and which encoded a draw after its last such wait (`geo_drawn`), ends with
  `barrierAfterStages:geometry beforeQueueStages:<its vertex-side part>` plus the usual barrier for the rest.
  (Without a draw after the wait the base rule stays: an encoder with no vertex work is not trusted to carry a
  vertex-stage wait.)
- Diagnostics in the passlog: `gr <res> <after>` (per-resource deferred wait), `V hit|miss|any ...` (a draw the
  base would have made wait), `ge` (in_pass kept waits deferred), `p <stages> r` (the producer split).

Not done: per-resource MTLFences (#220's ring) for the Fragment -> Fragment part. enc_fence.md showed the fragment
side completes passes in order anyway, so a fence from the producer pass gains little there; the vertex side was
where the waits were avoidable.

## 3. GPU time (hzd4 and hzd3, ABBA, `--no-images --uav-barriers`, median of per-run medians over frames 5-59, no vkd3d run active)

| capture | rounds | config | GPU busy ms [range] | vs base | span ms | CPU ms |
|---|---|---|---|---|---|---|
| hzd4 | 10 | base | 5.047 [5.006-6.853] | | 8.680 | 8.847 |
| | | RR_NARROW | 4.884 [4.725-5.030] | -3.2 % | 8.335 | 8.495 |
| hzd4 | 10 | base | 5.023 [4.965-5.221] | | 8.501 | 8.659 |
| | | RR_NARROW | 4.745 [4.732-4.898] | **-5.5 %** | 8.468 (-0.4 %) | 8.645 (-0.2 %) |
| hzd3 | 8 | base | 5.003 [4.984-5.028] | | 8.524 | 8.661 |
| | | RR_NARROW | 4.775 [4.747-4.806] | **-4.6 %** | 8.416 (-1.3 %) | 8.577 (-1.0 %) |

After merging origin/main 108102f (B2 flags on by default, QUEUE_THREADS=2, #239): hzd4, 10 rounds, base 5.257
[5.094-5.814], RR_NARROW 4.866 [4.828-5.187], **-7.4 %** (one vkd3d run of this branch was active throughout).
The flag-off census of the merged build equals main's (59 encoders etc.).

(The first hzd4 A/B had one vkd3d process running for its second half and one base outlier; the other two had
none, and their ranges don't overlap.) CPU cost: within noise (the resolution runs only for draws that would have
waited, ~790 per frame).

## 4. Metal System Trace (hzd4, deferred, `metal_trace.py summary` / `concurrency`, dense 59-frame window, ABBA)

| | perf state (Max/Med/Min %) | GPU busy | Vertex & Fragment at once | hidden by overlap | hidden, % of channel sum | >= 2 encoders at once |
|---|---|---|---|---|---|---|
| base 1 | 39/26/35 | 5.761 | 0.391 | 0.686 | 10.6 % | 0.597 |
| RR_NARROW 1 | 54/24/21 | 5.176 | **0.702** | **1.060** | 17.0 % | 0.951 |
| RR_NARROW 2 | 27/24/49 | 5.979 | **0.808** | **1.233** | 17.1 % | 1.111 |
| base 2 | 40/23/38 | 5.712 | 0.385 | 0.683 | 10.7 % | 0.596 |

ms per frame; perf states differ between runs, so compare the ratios: V&F at once roughly doubles (0.39 -> 0.70-0.81)
and the share of channel time hidden by overlap goes from 10.6 % to 17 %. Compute alongside V/F is unchanged
(0.13-0.15). D3DMetal on the M2 Pro: V&F at once 1.72, hidden 4.08 ms/frame; main + B2 there: 0.87 / 1.69.

## 5. Images

hzd4, one image run each, `tools/replay/compare.py`: before the merge, base -> RR_NARROW worst frame 0.0007 % of
pixels changed. After the merge: main -> RR_NARROW 0.0018 %, main -> flag off 0.0078 % (base vs base; the replay's
own nondeterminism, also 0.0026-0.0044 % on hzd3 in research/overlap2.md).

## 6. Tests

`tests/sync/rrnarrow.cpp` (`rrnarrowtest.exe`, in tools/run-tests.sh): pass A writes texture T in a slow pixel
shader (value at the end of a ~2M-iteration loop), T RENDER_TARGET -> NON_PIXEL|PIXEL_SHADER_RESOURCE, then
N1 a pass reads T in its pixel shader only (its vertex shader reads an unrelated buffer), N2 a pass reads T in its
vertex shader, N3 N1 + an unrelated pass + N2, N4 N3 in one command list (the barrier recorded while A is open:
the `in_pass` path), N5 N2 through a second SRV descriptor of T. Each scenario is one ExecuteCommandLists call of 6
iterations, every step its own list (except N4). A passlog of a run with the flag shows 24 `V hit` (every
vertex-shader read waits) and 35 `V miss` (pixel-shader-only and unrelated draws run free), 6 `ge`. Passed with the
flag on (4 runs) and off. Not shown: a failure with a build that skips the waits (such builds aren't run here
without asking). `cargo test`: `sig::tests::rdef_bindings_sm50`.

- tools/run-tests.sh: 30/30 with the flag on (with the B2 flags) and off; after merging origin/main 108102f 41/41
  on and off.
- vkd3d-proton (Mac, flag on with the B2 flags, -j 6): **561/599**, same as pm/m166-off.csv (561); differences
  only the known sdk_configuration flakes. An earlier run under heavy machine load (load average 40+) failed
  fence/queue timing tests; reruns of that subset showed the same kind of failures with the flag off too, and
  none specific to the flag.
  After the merge (B2 flags on by default): **563/599** with the flag (pm/m166-off.csv 561; +2 sdk_configuration flakes).

## Reproducing

```
export M4DX_UAV_TRACK=1 M4DX_LIST_CARRY=1 M4DX_PRODUCER_NARROW=1
M4DX_RR_NARROW=1 M4DX_PASSLOG=pl.log m4dx-replay hzd4 out --no-images --uav-barriers
python3 tools/replay/rr_census.py pl.log 20-39      # vwait_enc, v_*, Q_vf, V_hit/miss/any, B_rt_*
```
