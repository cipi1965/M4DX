<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Compute/render concurrency: async compute queues vs one queue (2026-12-06)

Question: s2's GPU-bound M2 Pro traces show D3DMetal hiding 4.1 ms/frame of GPU work by overlap (M4DX 1.4) and running
2.2 ms/frame of compute alongside vertex/fragment work (M4DX 0.8). Is that HZD's async compute queue, and what stops
M4DX from getting it?

All numbers here: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**, capture hzd3 (wire v27), main 54d399f.

## 1. What M4DX does with queues (no problem found)

- Each `ID3D12CommandQueue` is its own `MTL4CommandQueue` (`Queue::create`, `newMTL4CommandQueue`). The D3D12 queue type
  and priority are ignored; `MTL4CommandQueueDescriptor` has only `label` and `feedbackQueue` (SDK 27.2), so there is
  no priority or QoS to set.
- Queue barriers (Sync, the ECL barrier) are per queue in Metal 4. Nothing M4DX emits on one queue orders another.
- Shared-event waits: only `ID3D12CommandQueue::Wait` becomes a `waitForEvent` (lib.rs `queue_wait`), at that point in
  the queue. There is no wait per commit. Each commit adds one `signalEvent` on the queue's own timeline.
- The replay (`bin/replay.rs`) keeps the structure: it creates the same queues, submits in captured order, and
  turns Signal/Wait into real GPU signals/waits. What it can't keep is timing: Present waits for every queue to go
  idle, and the replay waits for every fence value the app read. So **frames never overlap in the replay**.

## 2. What HZD does with its compute queue (hzd3)

Queues: q0 DIRECT, q1 COPY, q2 and q3 COMPUTE (q3 unused). Per frame (60 frames, identical pattern):

| | submits | streams | ops |
|---|---|---|---|
| q2 COMPUTE | 2 | 2.9 KB + 2.1 KB | 37 + 23 dispatches, 2 barriers, 1 copy each |
| q0 DIRECT | 7 | 1.2 MB | ~1430 draws, **81 dispatches**, ~925 barriers |
| q1 COPY | 6 | small | one copy each |

The order inside a frame (frame 30, `capq.py` below):

```
SUBMIT q2 (37 dispatches) ; SIGNAL q2 f3=12662
~100 CPU polls of f3 (GetCompletedValue), then FENCE_WAIT f3>=12662     <- the CPU waits for the GPU
SUBMIT q2 (23 dispatches) ; SIGNAL q2 f3=12663
~100 CPU polls, FENCE_WAIT f3>=12663
WAIT q0 f3=12663 ; ... the frame's 7 direct submits ... ; PRESENT
```

- HZD's async compute work is small: in the replay its two commits take **0.094 + 0.047 ms** of GPU time per frame
  (`gpu.csv`, frame 30). Every other dispatch HZD records (81 per frame) is on the direct queue.
- HZD makes the CPU wait for each compute submit, and the direct queue waits for the second one before its first
  submit of the frame. So the compute work can't overlap that frame's direct work, whatever the backend does. It can
  only overlap the **previous** frame's direct work that is still on the GPU. That happens only when the CPU runs
  ahead of the GPU, as on the GPU-bound M2 Pro. It never happens in the replay, and rarely on the M5 Max live.

## 3. Where D3DMetal's compute overlap comes from (live M5 Max traces of #195)

`tools/trace/metal_trace.py concurrency` splits "compute alongside V/F" by the compute work's command buffer:

| per frame (ms) | D3DMetal live | M4DX live (b163663) | M4DX replay main | M4DX replay `M4DX_UAV_TRACK=1` |
|---|---|---|---|---|
| compute alongside V/F | 0.456 | 0.110 | 0.128 | 0.144 |
| ... compute from the same command buffer as the render work | **0.356** | 0.000 | 0.093 | 0.108 |
| ... from a command buffer with no render work | 0.100 | 0.109 | 0.016 | 0.016 |
| ... with the previous frame's render work | 0.000 | 0.001 | 0.000 | 0.000 |
| compute-channel time in render command buffers / others | 1.444 / 0.685 | 0.853 / 0.676 | 0.830 / 0.660 | 0.824 / 0.652 |

The live traces are not GPU-bound (D3DMetal at the Minimum perf state, M4DX at Medium). In them, D3DMetal's overlap
is **within the direct queue**: compute encoders running next to render encoders of the same command buffer. The
async queue adds 0.1 ms on both backends. On the GPU-bound M2 Pro, the "previous frame" row is the one that could
show async compute running next to the previous frame's rendering. s2's traces can answer that (recipe below).

## 4. What Metal 4 does (bench/asyncbench.m, results in bench/results/m5max-2026-12-06-asyncbench.txt)

K = 8 compute encoders (one dispatch each) and K = 8 render passes, with low-occupancy compute (32 threadgroups of
64 threads) unless noted. Overlap = (C + R − wall) / min(C, R).

| case | 0.2 ms compute / 1.75 ms render | 1.57 ms compute / 0.99 ms render |
|---|---|---|
| one queue, interleaved, no barriers | 61 % | 80 % |
| one queue, consumer barrier Dispatch→V\|F on each pass | 61 % | 63 % |
| one queue, consumer barrier Fragment→Dispatch on each dispatch | **41 %** | 69 % |
| one queue, producer barrier Dispatch→Dispatch on each compute encoder | 71 % | serialises the compute chain (3.25 ms) |
| two queues, no events | 81 % | 80 % |
| two queues, render queue waits on an event signalled before the compute work | 81 % | 85 % |
| two queues, render waits for the compute queue's first half | 66 % | 79 % |
| two queues, render waits for all compute | −34 % (serial) | −15 % (serial) |
| two queues, render committed first, compute 0.3 ms later | 82 % | 53 % |

With saturating compute (1024 threadgroups) nothing overlaps in any case (3–7 %).

- Metal runs two MTL4 queues concurrently with no setup. A wait on an event that is already signalled costs nothing.
  There is no priority setting, and none is needed.
- One queue with no barriers overlaps about as much as two queues. Queue barriers decide the overlap, not the
  number of queues.
- The barrier that hurts most is a compute encoder waiting for earlier fragment work (render→compute). A UAV barrier
  in M4DX was exactly that: its 'after' stages are every shader stage, so a dispatch after a UAV barrier waited for
  every render pass before it.

## 5. M4DX_UAV_TRACK=1 (this branch, off by default)

On by default in queue mode since 2026-12-06 (`M4DX_UAV_TRACK=0` off; off with `M4DX_ENCODE_ASYNC=0` unless `=1`).

Sync tracks which shader stages may have accessed UAVs since the last UAV barrier or full barrier of the list
(`Sync::uav_access`). It counts dispatches, draws whose pipeline declares UAVs in vertex-side stages or any stage
(`Pipeline::geo_uav_access` / `uav_access`, `sig::declares_uavs`, reads included because UAV barriers also order
reads before them against writes after), and stream output. A UAV barrier waits only for those stages. A transition
out of UNORDERED_ACCESS into a shader-read state (VB/CB, SRV, UAV) waits for those stages too. Every list starts
with all shader stages (earlier lists of the call are unknown), and full barriers reset the set.

Effect on hzd3 (`--uav-barriers`, i.e. UAV barriers as current builds record them), passlog frames 20–39:
- UAV-barrier and transition waits: 48 % become Dispatch-only, 25 % disappear, 26 % keep every shader stage (1 % other). Of
  those, 33 per frame are a list's first barrier, and 61 per frame follow a draw whose pipeline declares UAVs (HZD's
  G-buffer vertex shaders declare UAVs).
- Queue barriers: 229 → 221 per frame.
- Trace: compute alongside V/F **0.128 → 0.144 ms**, hidden by overlap 0.596 → 0.630, V&F at once 0.279 → 0.294.
- GPU busy, ABBA × 8 (`--no-images --uav-barriers`): main **5.966** [5.834–7.247], PR **5.978** [5.734–7.947]
  ms/frame. No measurable change on the M5 Max replay. Other agents' vkd3d runs were active during this A/B.

Why so little: the replay is not GPU-bound per frame (it runs frames in isolation), HZD's direct-queue dispatches are
mostly back-to-back compute lists whose first barrier must wait for everything, and the render passes after a
dispatch still wait for it (a real dependency, or a consumer barrier whose 'after' includes Dispatch). The live
GPU-bound M2 Pro is where it might show. The PR asks for an M2 Pro A/B and an HZD popcheck for that reason.

## 6. What's left, ranked

1. **The list-start conservatism** (33 waits on every shader stage per frame). The lists of one ExecuteCommandLists
   call are encoded separately at Close, so a list can't know what the previous list accessed. Passing the
   accessed-stage set from list to list would need a submit-time fix-up (a barrier in the next list's first
   encoder, chosen at submit). Estimated: most of the remaining render→compute waits on hzd3.
2. **Copies are full barriers on both sides** (33 `I` per frame on hzd3: `Sync::transfer`). Each one serialises
   everything around it. Narrowing copies to their D3D12 states is the larger lever for overlap in general. It
   overlaps the barrier census work (stats-barrier-kinds), so it is reported, not done.
3. **UAV declared vs written** (#209's DXIL scan): a read-only UAV in a vertex shader still has to order WAR, so
   #209's exact *writes* can't replace `declares_uavs` here. A separate "reads only" bit could let a later
   *read-only* stage skip the wait.

## Reproducing

- Queue structure: `python3 capq.py <capture>/capture.bin 30` (prints queues, per-frame call counts and frame 30's
  sequence with op counts per submit; kept in the agent's scratchpad, not in git).
- Microbenchmark: `clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/asyncbench.m -o asyncbench &&
  ./asyncbench [K csIters groups fsIters W]`.
- Concurrency split: `tools/trace/metal_trace.py concurrency <trace> [--process replay --window A:B --frames 60]`.
