# M4DX_UPLOAD_SPLIT: texture uploads out of the frame-start compute encoder (2026-12-10)

Opt-in, default off. Follows research/pass_cost.md §6 ("Next candidates" 1): the frame-start compute encoder of
Hellblade costs 886-970 µs on the M2 Pro (Apple8) under M4DX vs 301 + 151 + ~45 µs in three kicks under D3DMetal.

## What the encoder holds

hb1 replay, M4DX_PASSLOG (60 frames): the compute encoder with the 75 dispatches (f7d9df50 x29, 2839b55c x13,
8407d048 x10, 7061e0df x6, ...) also holds **50-444 CopyBufferToTexture uploads per frame (median 264)**, not ~44
as §6 estimated from one frame, plus 2-3 CopyBufferRegion copies. Each upload is folded into the open compute
encoder by `copy_encoder` -> `Sync::transfer_continue` (M4DX_COPY_NARROW is off), which costs an encoder barrier
(Dispatch|Blit -> Dispatch|Blit) **and** an All -> All queue barrier, and leaves everything pending for the next
dispatch. The uploads come after the dispatches, each wrapped in `SRV -> COPY_DEST` / `COPY_DEST -> SRV` transitions.

| encoder 0, per frame (median) | flag off | `=1` | `=2` |
|---|---|---|---|
| uploads in it | 264 | 0 (264 in the upload encoder before it) | 264 (at its start) |
| barriers in it (Q + e + 2 per folded copy + P) | **562.5** (133-921) | **33** (33-36) | **34** (34-40) |
| barriers in the upload encoder | - | 1 (All -> Blit queue barrier) | - |
| encoder barriers between uploads (overlapping texels) | - | 0 | 0 |

All 14294 uploads of the run (238 per frame on average) were moved (60 scans, one per frame); 0 stayed folded.

## How it works (queue.rs)

At a dispatch, buffer copy or upload that starts a compute run (no compute encoder open, or the ExecuteCommandLists
encoder still without work), `upload_scan` walks the list's stream ahead and collects the uploads that may move ahead
of everything from there to themselves. An upload qualifies only if no earlier command of the stretch may read or write
its destination texture or its source buffer footprint:
- dispatches: the SRVs and UAVs their pipeline's bindings resolve to through the bound compute root arguments and the
  descriptor heap (`RootSig::srv_uav_use_with` + `uavres::resolve`, whole resources; compute root state is followed
  through the stretch). Hellblade's compute shaders are SM 5.0 with RDEF stripped, so their bindings come from the
  bytecode's resource declarations (`dxbc_scan::bindings`; SM 5.0 has no resource arrays and no heap indexing, so a
  shader can't access an undeclared register). Anything that can't be told (heap indexing, unknown descriptors,
  another root signature) stops the scan;
- CopyBufferRegion: its source and destination byte ranges; uploads that stay: their texture and footprint;
- anything else stops it: aliasing barriers, predication, queries, clears, other copies, draws, ExecuteIndirect,
  the end of the list. D24 uploads (conversion kernel) never move.

The moved uploads are encoded before the run: `=1` in an encoder of their own whose blits wait for all earlier work
(a queue barrier All -> Blit; nothing is made to wait for the encoder as a whole), `=2` at the start of the run's own
encoder behind the same queue barrier. An empty ExecuteCommandLists encoder takes them at its start in both modes.
Two moved uploads that write overlapping texels get an encoder barrier between them (0 in hb1). At each upload's own
position in the stream, later work waits for the Blit stage (`Sync::need_int(Blit, compute|render)`), so a dispatch
continuing the encoder takes an encoder barrier and every later encoder a queue barrier after Blit, as for the folded
copy. The D3D12 transitions around the uploads stay where they were.

## M5 Max results (Apple M5 Max 40-core GPU, macOS 27.2.1, m4dx-replay x86_64 under Rosetta, M4DX_TEX_USAGE_NARROW=1)

Images: all 60 frames byte-identical, off vs `=1` vs `=2`.

Untraced, `tools/replay/m2ab.sh`, 8 interleaved rounds (rotated order), `--no-images --dealias-rt`, 8/8 rounds
kept (clock 1607-1618 MHz in every run):

| arm | GPU busy ms/frame | Mcycles/frame | barriers/frame | encoders/frame |
|---|---|---|---|---|
| off | 3.960 | 6.39 | 302.4 | 45.5 |
| `=1` | 3.549 (**-10.9 %**, IQR -11.2..-10.0) | 5.73 (-11.0 %) | 145.5 | 46.2 |
| `=2` | 3.538 (**-11.0 %**, IQR -11.4..-10.4) | 5.71 (-11.1 %) | 145.6 | 45.5 |

Metal System Trace, encoder 0 (median over frames 5-59 of each run; runs in B S S B order):

| run | encoder 0 C µs | upload encoder C µs | frame start -> depth prepass µs |
|---|---|---|---|
| off (9 runs) | 768-1017, median 905 | - | median 908 |
| `=1` (9 runs) | 205-288, median 246 | 92-102 | median 372 |
| `=2` (2 runs) | 292 / 428 (uploads inside) | - | 295 / 431 |

So the M5 Max does pay for these barriers: about 0.5-0.6 ms of serialised blits per frame at the start of the frame.
In the traced runs the GPU clock was lower and moved run to run (890-1240 MHz), and lower with the flag (the shorter
frame ramps the clock less); per-frame busy there was B 4.26-5.95 ms vs `=1` 4.89-6.71 ms, but in Mcycles (busy x
the run's clock, 2 x B S S B with the clock logged) B median 6.0 vs `=1` 5.5 Mcycles per frame (-7.5 %). The untraced, clock-matched A/B
above is the figure to use.

Tests with `M4DX_UPLOAD_SPLIT=1` (M5 Max, CrossOver 26.3): `tools/run-tests.sh` 76/76 pass; vkd3d-proton 562/599
(baseline 562/599; only the known flaky `test_sdk_configuration*` timeouts moved).

## Not done / needs

- **M2 Pro (Apple8) live A/B** before any default change: Apple8 pays 6-20 µs per MTL4 barrier and 10-20 µs per encoder
  boundary (research/m3vm4_sync.md), so the 529 barriers saved per frame should matter more there; `=1` adds one encoder,
  `=2` none (try both). Popcheck too: this moves GPU work.
- Hazard notes: the dispatch access sets come from the descriptor heap at encode time (the same assumption as
  M4DX_RR_NARROW and M4DX_DISPATCH_OVERLAP); placed resources that alias without an aliasing barrier, or a UAV counter
  inside an upload's source buffer, are not seen.
