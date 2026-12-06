<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Copies and uploads on Apple unified memory: census and levers (2026-12-06)

Question: HZD has a copy queue and ~33 (hzd3) to ~48 (hzd4) copies per frame, all with full barriers on both sides
by default. How much GPU time do copies, uploads and their barriers cost, and which lever (CPU uploads, batching,
queue placement, narrower barriers) is worth building?

Machine for every number here: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**. Replay of capture hzd4,
main 9bf7b2f, queue mode (the default) with `M4DX_UAV_TRACK=1 M4DX_LIST_CARRY=1 M4DX_PRODUCER_NARROW=1` (B2).

**Result: copies are not where the GPU time goes.** All copies together take ~0.15 ms of GPU channel time per
frame (~3 % of 5.3 ms busy), almost all of it bandwidth-bound texture copies on the direct queue that the frame
depends on right away. Upload traffic is ~70 KB per frame. The barrier-related idle that batching or narrowing
could remove is at most ~25 µs per frame (< 0.5 %), and `M4DX_COPY_NARROW=1` (#216), which already narrows every
direct/compute copy but one, measures within noise. No lever reaches the 1 % bar, so this branch adds only the
census instrumentation and this note.

## 1. Census (tools/replay/copies.py over `M4DX_PASSLOG`)

New passlog lines: `Qt <queue> <type>` at queue creation and `y <kind> <bytes> <src heap> <dst heap> <detail>` per
copy. hzd4, 60 frames, per frame (rule = the barrier rule with `M4DX_COPY_NARROW=1`; without it every copy but the
deferred query resolves is "full"):

| queue | kind | heaps | per frame | bytes/frame | median | max | rule with COPY_NARROW=1 |
|---|---|---|---|---|---|---|---|
| direct | buffer (ResolveQueryData, timestamps) | DEFAULT→READBACK | 14.00 | 112 | 8 | 8 | deferred to CB end (#224) |
| direct | texture→texture | DEFAULT→DEFAULT | 10.00 | 7.25 MB | 4,000 | 4.1 MB | narrow 9, full 1 |
| direct | buffer readback | DEFAULT→READBACK | 7.00 | 1.69 MB | 88,960 | 1.31 MB | narrow |
| copy | buffer upload | UPLOAD→DEFAULT | 5.75 | 67.5 KB | 128 | 1.31 MB | full |
| copy | buffer→texture upload | UPLOAD→DEFAULT | 4.85 | 3.8 KB | 512 | 2,048 | full |
| direct | texture→buffer readback | DEFAULT→READBACK | 4.00 | 11.8 KB | 3,072 | 6,400 | narrow |
| compute | buffer readback | DEFAULT→READBACK | 1.63–1.72 | 320 KB | 262,160 | 262,160 | narrow |
| copy | buffer readback | DEFAULT→READBACK | 0.28–0.37 | 34–42 KB | 100,016 | 262,160 | narrow |
| compute | buffer→texture upload | UPLOAD→DEFAULT | 0.12–0.15 | ~60 | 512 | 512 | full |
| **total** | | | **47.75** | **9.4 MB** | | | |

hzd3 was not censused (the run was stopped when the work was reprioritised); the task brief's ~33 copies per frame
for hzd3 is the older count.

What the copies are (hzd4 frame 30):
- Direct texture copies: two `CopyResource`s of the 1280x800 Depth32Float_Stencil8 depth buffer (after a render pass,
  transitioned back to DEPTH_WRITE right after: the next pass depends on them), one 1280x800 RGBA8 sRGB colour copy,
  a 160x100x48 3D texture (3 MB), and a `CopyResource` of a 6-mip R32Float chain (160x100 … 5x3), which arrives as 6
  per-subresource copies, each in its own encoder. Then 4 texture→buffer readbacks of mips 2–5 of the same chain
  (auto-exposure), sharing one compute encoder.
- Copy queue: 6 `ExecuteCommandLists` per frame of tiny uploads (128x1 RGBA8/RGBA32F textures, 64–1024-byte
  buffers, one 1.3 MB buffer every few frames). DEFAULT buffers are not transitioned on the copy queue (implicit
  promotion), so COPY_NARROW's `copy_known` never accepts them.

## 2. GPU time (Metal System Trace, diagnostic `M4DX_DIAG_COPY_LABEL=1`)

The diagnostic puts each copy in its own labelled encoder (`cpb<src><dst>`, `cpu`, `cpr`, `cpt`) so the trace can
attribute it; copies already have full barriers on both sides, so this changes little else. hzd4, B2 flags,
60 frames (window after the last ≥ 30 ms idle, 0.712 s), per frame:

| label | encoders | channel µs | median µs | max µs |
|---|---|---|---|---|
| texture→texture (direct) | 10.00 | 83.4 | 3.42 | 157.1 |
| buffer DEFAULT→READBACK (all queues) | 8.77 | 23.1 | 2.12 | 77.6 |
| buffer→texture upload (copy) | 4.87 | 18.9 | 2.75 | 67.5 |
| buffer UPLOAD→DEFAULT (copy) | 5.67 | 15.5 | 2.04 | 63.5 |
| texture→buffer readback (direct) | 4.00 | 11.0 | 2.71 | 4.9 |
| **all copies** | | **151.9** | | |

GPU busy (union) 5.30 ms per frame. Runs of consecutive copy encoders: the 6-mip chain takes 19.8 µs wall
(17.9 µs busy), the 4 readbacks 11.8 µs wall (10.7 µs busy), the depth + colour pair 22.6 µs wall (22.3 busy). So
merging each run into one encoder without barriers can save at most the wall−busy difference plus a few µs of
encoder overhead: **≤ 25 µs per frame (< 0.5 %)**.

Idle next to the direct texture copies (no other work running): 70 µs before and 146 µs after per frame, but
those copies sit between a render pass and the transitions back (depth → DEPTH_WRITE, colour → SRV) that the next
pass waits on: a real dependency, not barrier overhead. Copy-queue copies show 1.8–3.1 ms of idle around them per
frame: the replay is CPU-paced and the copy queue's tiny command buffers run when the GPU is otherwise idle.

## 3. Levers considered

| lever | finding | estimate |
|---|---|---|
| UPLOAD→DEFAULT buffer copies as CPU memcpy at submit | DEFAULT heaps are `StorageModePrivate`; making them Shared changes every placed texture in those heaps (no lossless compression). Copy-queue upload traffic is ~70 KB and ~34 µs of GPU per frame on a queue that is idle anyway. Exact only when the copy queue is idle and has no pending wait at submit. | < 0.1 % GPU; small CPU (6 commits/frame stay, they also signal fences) |
| texture uploads via `replaceRegion` | same storage problem (Private textures); 4.9 uploads of ≤ 2 KB per frame | ~0 |
| batch consecutive copies into one encoder, no barrier between hazard-free ones | the only runs are the 6-mip `CopyResource` and the 4 readbacks | ≤ 25 µs/frame (< 0.5 %) |
| copy-queue work on the direct queue | research/xqueue_kick.md: 5 of 6 cross-queue waits per frame are on reached values (free), the 6th costs ≤ 35 µs; merging throws away overlap and needs a deadlock fallback | ≤ 35 µs/frame |
| narrow copy barriers (`M4DX_COPY_NARROW=1`) | already narrows 9/10 texture copies and every readback; the copy-queue uploads stay full (implicit promotion). ABBA below | within noise |
| drop the after-side Blit wait of narrowed copies | the copies are followed by the transitions that depend on them | ~0 |

## 4. ABBA (hzd4, `--no-images`, B2 flags, main 9bf7b2f binary)

B2 vs B2 + `M4DX_COPY_NARROW=1`, same binary, 8 rounds (16 runs each), median [range] of per-run medians:

| | GPU busy ms/frame | GPU span ms/frame | CPU ms/frame (mean) |
|---|---|---|---|
| B2 | 5.418 [5.274–6.688] | 9.503 [8.930–14.738] | 10.22 |
| B2 + COPY_NARROW=1 | 5.384 [5.286–6.366] | 9.657 [8.873–15.182] | 10.28 |
| difference | −0.6 % | +1.6 % | +0.5 % |

The ranges are wide (other agents were loading the machine) and overlap completely: within noise, as in #216.

## 5. Reproducing

- Census: `M4DX_PASSLOG=pl.txt m4dx-replay <cap> <out> --no-images`, then `tools/replay/copies.py pl.txt`.
- GPU time: `M4DX_DIAG_COPY_LABEL=1` + Metal System Trace of the replay (tools/trace/README.md); copy encoders are
  labelled `cpb<src heap><dst heap>`, `cpu`, `cpr`, `cpt` (event-label in metal-gpu-intervals). Measurement only:
  each copy gets its own encoder.
