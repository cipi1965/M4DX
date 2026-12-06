<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Pass merging beyond #208/#209: census on hzd4 (2026-12-06)

Question: D3DMetal turns HZD's 18 G-buffer passes into 4 encoders (research/hzd_encoders.md). Which of our render pass
ends could still merge with the next pass, and how many encoders and bytes would that save?

Setup: M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3. Replay of `captures/hzd4` (60 frames), main 3dbc920 with the
B2 flags (`M4DX_UAV_TRACK=1 M4DX_LIST_CARRY=1 M4DX_PRODUCER_NARROW=1`), `--uav-barriers`, `M4DX_PASSLOG`.
Tool: `tools/replay/passmerge_census.py <passlog>` (58 frames; first and last skipped). Bytes are the store plus
the load of every split attachment, uncompressed, so an upper bound.

## Result: almost nothing is adjacent-mergeable

142.5 render passes per frame (as many as D3DMetal's ~159 render encoders in its all-null trace, or fewer: encoder
count is not where we differ). Each pass end against the next render pass:

| next pass | per frame | pass end reasons | split bytes/frame |
|---|---|---|---|
| different attachments | 128.6 | set_rts 98.8, barrier 12.0, end_of_list 6.7, clear_rtv 6.1, dispatch 2.0, clear_dsv 2.0, copy 1.0 | — |
| same attachments, compute/copy/clear between | 8.9 | barrier 4.0, dispatch 3.9, copy_texture 1.0 | 275 MB |
| same attachments, only barriers on other resources between | 1–2 | barrier | 35–101 MB |
| superset/subset of the attachments, same size | 2.0 | set_rts 1.0, barrier 1.0 | — |
| same attachments, across a chunk commit | 0–1 | barrier | 0–68 MB |

- **Different attachments (90 %)** are post-processing chains: single-draw passes ping-ponging between targets or
  walking a mip chain, each sampling the previous one's output (an RT→SRV transition between every pair). Real
  Fragment→Fragment dependencies on different targets: no merge is possible in Metal, whose attachments are fixed
  per encoder.
- **Same attachments, compute between (8.9)**: the G-buffer (5 RT + D32S8, 1280x800) and the 1024² shadow map are
  split by GPU-culling dispatches. Each dispatch rewrites a buffer (`1 → 8`, VERTEX_AND_CONSTANT_BUFFER → UAV) that
  the previous pass read as vertex data, and the next pass reads it again (`8 → 1`): a WAR before and a
  Compute→Vertex RAW after. The dispatch can't move above or below the passes, and Metal has no compute inside a
  render encoder. The G-buffer is 5 encoders here vs D3DMetal's 4: already at parity after #208/#209.
- **Barriers only (1–2)**: a transition of a resource no draw of the open pass wrote (`DEPTH_WRITE → DEPTH_READ|SRV`
  of another depth buffer) ends the pass, because Sync::in_pass can't tell that its producer is an earlier
  encoder. Keeping the pass open with a queue barrier would be legal. 1–2 encoders per frame.
- **Subset/superset (2)**: `640x400 c0 c1 d(ro)` then `c3 d(ro)`. Merging needs pipeline variants with the other
  slots as write-mask-0 attachments (Metal requires pipeline and pass formats to match). Not worth it for 2.

The 2026-12-06 oracle replays (#238, research/oracles.md) agree: "barriers no longer end render passes" removes 2 of
160 encoders per frame on hzd4, +0.1 % busy.

## The one real class: interleaved shadow maps (reorder)

HZD draws two 2048² D32 shadow maps as interleaved per-list segments: each list of one ExecuteCommandLists call
draws map A, then map B (`SetRenderTargets` between, plus UAV barriers that order nothing because no draw touches a
UAV). Every segment is its own encoder with Load/Store of the whole map and a Fragment→Fragment queue barrier at its
start. D3DMetal doesn't merge these either (17 shadow encoders in its trace).

| class | encoders/frame saved | bytes/frame (upper bound) |
|---|---|---|
| reorder: same attachments as an earlier pass, only independent passes and no-op separators between | 8.5 (7.7 at 2048², 0.7 at 1024²) | 265 MB |

That is most of the coordinator's 215 MB/frame of depth store-then-load pairs (store-elide census).

### Prototype: `M4DX_PASS_MERGE=1` (branch `pass-merge`, no PR)

Queue mode, `M4DX_QUEUE_THREADS=1`. At a SetRenderTargets of disjoint targets, when the rest of the list (and the
next list of the call) returns to the open pass's targets with only state, draws and UAV barriers between, the open
pass is *parked*: it stays open and the other pass is encoded in a side command buffer (`Sink::side`), committed after
the current one (`QueueState::ended`, `Sink::defer`). SetRenderTargets back to the parked targets swaps the two;
anything else (a draw of a pipeline with UAV access, stream output or emulation, a real barrier, a dispatch, copy,
clear, query, discard) ends both first and continues in the side command buffer. A pair can be carried into the next
list of the call (`Carry::parked`). UAV barriers only count as no-ops with `M4DX_UAV_TRACK=1` (and `M4DX_LIST_CARRY=1`
across lists).

One image replay of hzd4 (same flags as above): **142.5 → 135.2 render encoders per frame** (each shadow map becomes
one encoder of 174 and 552 draws), images within replay noise (worst 0.004 % of pixels, max diff 32; replay vs replay
is 0.006 %, research/replay.md). No GPU errors.

Not done (stopped on the coordinator's request after the oracle result): the flag-off image check, timing A/B,
metal_trace V&F overlap, `tests/sync/passmerge.cpp` (written, not run), tools/run-tests.sh and vkd3d. So the
prototype's GPU effect is unknown; expected small on the M5 Max (7 fewer encoders, mostly depth tiles that compress
well) and larger only where bandwidth is short (M2 Pro/M4).

## What's left

- Shadow-map reorder: finish and measure the `pass-merge` branch if the bandwidth matters on the M2 Pro (an A/B
  there decides it). It is the only class with more than 2 encoders per frame.
- The V&F overlap and boundary-idle gap to D3DMetal is not an encoder-count gap: we already have fewer render
  encoders. Look at what the encoders wait for (barriers, Fragment→Fragment queue barriers at pass starts, the
  render→render stages that `rr-narrow` works on) rather than at merging.
