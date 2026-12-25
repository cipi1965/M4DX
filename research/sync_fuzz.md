<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Random programs against M4DX's synchronisation (2026-12-25)

`src/unix/src/sync_fuzz.rs` makes random, valid D3D12 command streams (24 commands, 64x64 textures, 16 KB buffers) and looks for lost waits:

| test | GPU | what it does |
|---|---|---|
| `sync_fuzz_order` | no | records the Metal calls M4DX encodes and computes from their barriers which command waits for which. Two commands that touch the same memory, one of them writing, must be ordered. 3000 programs, about 2 s, part of `cargo test`. |
| `sync_fuzz_power` | no | tests the check: takes each encoded barrier out of the recording and counts how often the check notices. |
| `sync_fuzz_gpu` | yes, `--ignored` | runs the programs and compares the contents with a run of one command at a time. |
| `sync_fuzz_in_pass` | yes, `--ignored` | two draws of one pass, the second reads at another pixel what the first wrote. |

`cargo test` also runs `sync_fuzz_order_default`: main's defaults must keep exactly the 353 failures known below. Reviewed in research/lost_waits.md
(what D3D12 and Metal document, games, cost, and a fourth kind of lost wait between ExecuteCommandLists calls that this test can't see).

`FUZZ_VERTEX=1` adds vertex shaders that write UAVs, `FUZZ_VERTEX=2` constant buffers as well (tests `sync_fuzz_order_vertex`, `sync_fuzz_order_constant`). `sync_fuzz_order_in_pass`
holds two programs from those sets that all the switches used to miss (research/lost_waits.md, kind 2).

A failing program is reduced and printed with its barriers. Usage: head of the file.

## Results of the order check

Offline, so the machine doesn't matter to the counts (run on an M2 Pro, macOS 27.2.1). 3000 programs from seed 1, 58,696 commands:

| build | programs with a missing order |
|---|---|
| main 6aa486a, and this branch with every switch at 0 (the same encoding, compared by a digest) | 353 |
| only `M4DX_COPY_TAIL=1` (#356) | 101 |
| all four switches but `M4DX_COPY_TAIL` | 242 |
| all four but `M4DX_SYNC_CHAIN` | 14 |
| all four but `M4DX_PASS_WAR` | 32 |
| all four but `M4DX_INPASS_SPLIT` | 45 |
| all four | 0 |

All four on, other seeds: 0 of 60,000 (24 commands), 0 of 100,000 (8 commands), 0 of 8,000 (70 commands).
So #356 closes the lost waits it is meant to close, but isn't silent: the other 101 are three further kinds, all on main today. The third had a
switch already.

### 1. A chain of transitions with no work in between (`M4DX_SYNC_CHAIN`)

    Dispatch writes T;  T: UNORDERED_ACCESS -> PIXEL_SHADER_RESOURCE;  T: PIXEL_SHADER_RESOURCE -> NON_PIXEL_SHADER_RESOURCE
    a draw whose vertex shader reads T            <- doesn't wait for the dispatch

    Copy B <- D;  D: COPY_SOURCE -> DEPTH_READ;  D: DEPTH_READ -> DEPTH_WRITE;  | next list:  draw to D     <- doesn't wait for the copy

Each transition becomes "the after state's stages wait for the before state's stages". If no work ran in the middle state, nothing carries the
first wait on to the last state. Fix: `Unmet` keeps, for each resource, the stages not yet waited for, and the next transition repeats them.

### 2. Write after read in one render pass (`M4DX_PASS_WAR`, only together with `M4DX_INPASS_SPLIT`)

    Draw: the pixel shader reads B;  | next list:  B: PIXEL_SHADER_RESOURCE -> UNORDERED_ACCESS;  draw to the same target, writes B

The second list continues the pass. Its queue barrier orders the pass against earlier encoders, not against the pass's own earlier draws.
The same inside one list where vertex shaders read first and then write (no barrier within a pass orders those). Fix: the first draw
that may write UAVs ends the pass. One more form, 1 in 20,000 programs: a draw in between with a vertex shader that reads something else takes the
deferred vertex wait inside the pass, and it was then missing in the next pass (fixed with `geo_again`).
research/inpass_split.md had found the pixel shader form with a hand-written test on an M5 Max.

### 3. Write, then read, in one render pass (`M4DX_INPASS_SPLIT`, there since 2026-12-07)

    Draw: the pixel shader writes B;  B: UNORDERED_ACCESS -> PIXEL_SHADER_RESOURCE;  draw to the same target, reads B at another pixel

M4DX keeps the pass open and puts a fragment-to-fragment encoder barrier into it. On an M2 Pro that has no effect at other pixels (next section).
research/inpass_split.md got correct results for this on an M5 Max, and left the M2 Pro open.

## Results on the GPU

M2 Pro 16-core GPU, macOS 27.2.1. The contents are compared with a run of one command at a time.

| test | result |
|---|---|
| `sync_fuzz_in_pass`, `M4DX_INPASS_SPLIT=0` (the default) | 300 of 300 runs wrong (1 and 4 samples, short and long first draws; up to 4048 of 4096 pixels) |
| the same, `M4DX_INPASS_SPLIT=1` | 0 of 300 |
| `sync_fuzz_gpu`, all four switches | 0 of 1101 programs wrong, 3 runs each |
| all but `M4DX_INPASS_SPLIT` | 1 of 781 programs wrong (case 3) |
| `M4DX_COPY_TAIL` and `M4DX_INPASS_SPLIT` only, just the programs with a missing order | at least 4 programs wrong; stopped by a GPU error, see below |

All 4 have a write after read of case 2; in seed 5675 other missing orders may play a part. Reduced, each was wrong in 50 of 50 runs, the shortest being

    Draw to T reads P;  | next list:  P: PIXEL_SHADER_RESOURCE -> UNORDERED_ACCESS;  draw to T, the vertex shader writes P

Case 1 (chain) has not been seen going wrong on the GPU: only the order check finds it.

**The GPU error** (since then run again within its memory, see research/lost_waits.md): "Insufficient Memory" (kIOGPUCommandBufferCallbackErrorOutOfMemory), no hang. The test caused it: the order check inside it never let
its upload memory be reused and had allocated 24,447 blocks of 1 MB. Fixed (`encode_lists` window); a process now stays at about 33 MB for 3000
programs. Main's own setting was not run through `sync_fuzz_gpu`
(`FUZZ_MISSING=1` with every switch at 0).

## How far the check can be trusted

The model (head of `sync_fuzz_trace.rs`) is only as right as this repo's measurements of Metal 4 barriers; `FUZZ_DOC=1` uses Apple's documented rules instead. What was done about it:
- The recording must show every access a command is said to make, or the test stops. So a Metal call that isn't wrapped can't hide anything.
  Clears of render targets are the exception (M4DX may merge or defer them): a clear that was lost altogether is only seen by `sync_fuzz_gpu`.
- `sync_fuzz_power`, 300 programs: noticed when taken out are 1578 of 6073 queue barriers, 47 of 4185 producer barriers and 407 of 1216
  encoder barriers. M4DX's barriers overlap, so most single ones aren't missed; for producer barriers the test of the check is weak. The test doesn't say whether a barrier is unnecessary in general.
- `FUZZ_STRICT=1` drops the assumption that a pass's vertex work runs before its fragment work: 3 of 3000 then lack an order, all a vertex shader
  reading what a later draw's pixel shader writes. That relies on how Apple's GPUs work, not on a barrier.
- A fragment-to-fragment barrier within a pass doesn't count, because of the M2 Pro result. `FUZZ_INPASS=1` counts it: main then has 305 instead of 353.
  The first version of the model did count it, and `sync_fuzz_gpu` showed that this was wrong.
- What it reports are orders D3D12 requires and Metal isn't told about. Not each of them goes wrong on a given GPU.

Not generated, so not covered:
- **Between ExecuteCommandLists calls and queues**: the order check looks at one call. `sync_fuzz_gpu` runs several calls, every fourth program on two
  queues with fences, but both are direct queues; no copy or compute queue type, and no resource used by both at once.
- **Programs with ExecuteIndirect and a missing order** don't run on the GPU: wrong arguments could be a huge dispatch.
- **Aliasing**: one pair of buffers and one pair of textures, each exactly on top of its twin, always cleared after the switch. No partial overlap, no heap
  tier 2 mixes, no aliasing without a barrier.
- **ExecuteIndirect**: draws and dispatches with one or two records, with and without a count buffer. No per-command root arguments, no indexed draws,
  no emulated pipelines, no predication.
- **Render passes**: up to two colour targets and depth, 1 or 4 samples. No subresources (every barrier is for the whole resource, one mip, one slice; one unit test covers a chain on two mips),
  no read-only depth, no stencil, no stream output, no mesh or tessellation pipelines, no enhanced barriers, no index or vertex buffers.
- **M4DX's other ways**: parallel chunks (`M4DX_QUEUE_THREADS` > 1), the encode modes without a `SyncTail`, render target compression copies
  (`M4DX_RT_COMPRESS`), stereo, upscaling, timestamps.
