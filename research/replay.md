<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Frame capture and replay (per-PR testing without the game)

Capture a few seconds of a game once. Then any M4DX build replays them natively, without Wine and without the
game, in seconds. Each replay writes the presented image of every frame and the GPU time of every frame and
commit, so a script can diff a base build against a PR build and gate on both.

Status: prototype (2026-12-05). Works end to end on HZD (see "Results"). Machine for all numbers: M5 Max 40-core
GPU, macOS 27.2.1, CrossOver 26.3.

## Quick A/B: tools/replay-ab.py (2026-12-24)

`tools/replay-ab.py` compares two builds or two settings on recorded frames: pictures, GPU busy ms and Mcycles, CPU
instructions, bridge and encode ms, encoder/barrier counts, pipeline creation time, each with a 95 % interval and a verdict.

```sh
tools/replay-ab.py -c hellblade,hzd -b "M4DX_RT_COMPRESS=0"   # this tree: default against one setting
tools/replay-ab.py -c all -a wt-main -b wt-mybranch           # two built worktrees
tools/replay-ab.py -c all -b wt-mybranch --cpu-only           # encode work only, no GPU work
tools/replay-ab.py -c all                                     # A/A: must say "same"
```

It rests on these replayer options (2026-12-24):
- `--loops N` runs the recorded window N times in one process, so 10 recorded frames give seconds of steady GPU work with
  every pipeline already made. Before each pass the handle maps and the CPU-visible memory go back to the window's start
  (pages the window changes are saved in the first pass), objects the window releases are kept, fence values move up by 2^32.
  GPU memory carries on, so pictures come from the first pass only.
- `--cpu-only` commits an empty command buffer in place of the encoded ones, and skips the snapshot's GPU contents.
- `--layout captured|natural`: a capture now records the MTLTextureUsage each texture was created with and the
  M4DX_RT_COMPRESS decision. `captured` (default) creates them the same way, so raw heap contents fit. `natural` (default when
  `M4DX_RT_COMPRESS` or `M4DX_TEX_USAGE_NARROW` is set) lets the build decide; a placed texture whose usage differs gets memory of its
  own and its contents are copied through an alias in the captured layout. Set it when a branch changes texture layouts.
- `--pack DIR` turns `capture.bin` into `capture.binz` (4 MiB LZFSE blocks, threads both ways; no new dependency).
- `tools/replay/vertex_census.py <capture dir>` (CPU only, reads .bin and .binz): vertex layouts, strides and unique vertices of the
  largest G-buffer and shadow draws, vertices per layout type, and what draws after a mid-pass depth copy write (`--after-copy`).
  `--indices --check` tests the parsing: every index must lie inside every bound vertex buffer.
Captures also leave out private heap memory no live resource covers (`heap_bytes_unused` in meta.json).

## Usage

```sh
tools/build.sh                                   # also builds src/unix/target/x86_64-apple-darwin/release/m4dx-replay
# 1. capture (once per game/scene), in the game's bottle:
tools/hzd.sh launch M4DX_CAPTURE=/path/cap M4DX_CAPTURE_TRIGGER=/path/go M4DX_CAPTURE_FRAMES=60
#    ...get to the scene, then: touch /path/go     (or M4DX_CAPTURE_START=<present number>)
#    the log says "m4dx: capture done"; the game keeps running normally after the window.
# 2. replay with each build (x86_64 binary, runs under Rosetta like the live unix side):
REPLAY=src/unix/target/x86_64-apple-darwin/release/m4dx-replay
$REPLAY /path/cap /tmp/base          # base build
$REPLAY /path/cap /tmp/pr            # PR build (another worktree's binary)
# 3. compare:
tools/replay/compare.py /tmp/base /tmp/pr        # exit 1 on regression
tools/replay/compare.py /path/cap/live /tmp/pr   # against the live run's own images
```

Capture variables:
- `M4DX_CAPTURE=<dir>`: turns capture on (read once at load).
- `M4DX_CAPTURE_START=<n>`: the window starts after Present number n (default 600).
- `M4DX_CAPTURE_TRIGGER=<file>`: or after the first Present once the file exists (Present numbers depend on load times).
- `M4DX_CAPTURE_FRAMES=<n>`: frames to record (default 60).

Replay output (`OUT/`): `frame_NNN.png` (back buffer at each Present, 8-bit RGBA, alpha forced to 255),
`frames.csv` (frame, GPU busy ms = union of the frame's commit intervals, GPU span ms, commits, CPU ms without
pipeline creation, bridge ms, encode ms), `gpu.csv` (every commit: GPU start/end from `MTL4CommitFeedback`),
`summary.json` (with `window_calls`: calls and ms per unix call id over the window).
`--no-images` skips the readbacks.
`--dealias-rt` makes placed RT/UAV/typed-DS textures committed (research/tex_compression.md). Without it the replay
sets `M4DX_TEX_USAGE_NARROW=0` unless the variable is set: hzd3/hzd4 were captured with PixelFormatView on every
texture, and the narrowed textures of the default level 1 (since 2026-12-07) don't fit their placements. hb1 and
ret1 replay fine with `M4DX_TEX_USAGE_NARROW=1` and should use it, or they run with PFV on every texture, unlike the
live game (research/pass_cost.md). The other
defaults of that date (`M4DX_ENC_FOLD`, `M4DX_TS_INLINE`, `M4DX_GPU_EVENT`) apply to replays as to live runs: an A/B
against a build from before them needs `=0` on the newer arm to compare like with like.
CPU ms is the frame's wall time: it includes the replayer's own work (reading the capture, patching streams, about
1.5 ms/frame on HZD) and time the CPU waits for the GPU. For the unix side's CPU cost use **bridge ms** (time inside
unix calls, pipeline creation and fence waits excluded) and **encode ms** (LIST_ENCODE, encoding at Close, alone).
HZD hzd3 on main (M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3): bridge ~5.0 ms/frame, encode ~4.3, cpu ~13.
With `M4DX_STATS=1` the report is flushed at window start, after frame 5 and at the end: the last one covers frames
5 to the end (per-op CPU times in `op_ms` with `M4DX_STATS=2`; `M4DX_STATS=1` leaves the per-op timers off
because they add to bridge ms).

compare.py: per frame max/mean absolute RGB difference and % of pixels where a channel differs by more than
`--tol` (8); fails above `--max-changed` (0.5 %) in any frame, or when the median per-frame GPU busy time is more
than `--max-gpu` (5 %) slower. Needs numpy (and macOS `sips` for PNGs not written by M4DX).

## Design

Capture lives in the unix side (`src/unix/src/capture.rs`); the replayer is a bin target of the same crate
(`src/unix/src/bin/replay.rs`) that links the same code and calls the same unix-call functions (`lib.rs`
`REAL[]`), so a PR's changes to encoding, sync, pipelines or shader conversion are exercised for real.

- **Hook.** `__wine_unix_call_funcs[i]` is `entry::<i>`: `if capture::on() { capture::call(..) } else { REAL[i](..) }`.
  `on()` is one relaxed load of a static set by a load-time constructor. Other costs when off: one `OnceLock`
  check per commit (GPU-time hook) and one `Option` check per Present (offscreen swapchains).
- **Before the window**, every successful creation call (device, queue, heap, buffer, texture, views, samplers,
  root signatures, pipelines, fences, swapchain and resize, allocators, lists encoded at Close) is kept in memory
  with the memory its params point to (shader bytecode, root signature arrays, command streams), keyed by the
  handle(s) it returned, with references to the records of the handles it took (a pipeline keeps its root
  signature's record alive after the app releases it). Release drops the key. A submitted list encoded at Close
  is dropped (it was committed; a later submission encodes from the stream).
- **Window start** (inside the Present that triggers it, with all calls blocked): wait for every queue, write
  all live records in creation order, then the contents: placement heaps raw (an aliasing buffer over the
  heap, so aliased placed resources come back exactly; private heaps through a staging blit), committed buffers,
  every subresource of committed textures and back buffers (both planes of depth-stencil), fence values, and the
  back buffers' resource IDs. CPU-visible memory (upload heaps, committed upload buffers, host heaps) gets a
  shadow copy (upload and readback heaps: custom write-back heaps are READBACK in M4DX and HZD writes one).
- **Window.** Calls are serialised (an RwLock, exclusive during the window; FENCE_WAIT runs unlocked and is
  recorded when it returns). Each call is written with its params after the call (inputs and outputs) and the
  memory it points to. Before every submit (and CPU fence signal) the upload memory is compared with its shadow
  in 4 KiB pages; changed runs are written as memory records. At each Present the live back buffer is saved as
  `live/frame_NNN.png`. Upload heaps are not write-combined while capturing (CPU reads of WC memory are slow).
- **Replay** reads the file in order. Handles, GPU addresses and `gpuResourceID`s differ from the live run, so
  it keeps old -> new maps, updated in call order (handle values are reused after release): handles from every
  call's outputs, GPU VA ranges per heap / committed buffer / host buffer (`Heap::va`), resource IDs from
  texture/view/buffer-view creation and back buffers, sampler IDs. It rewrites them in call params, in every
  command stream (each op's handle, VA and view-ID fields) and in shader-visible descriptor heaps: a CPU region
  becomes a descriptor heap when a stream's SetDescriptorHeaps points into it; its entries (24-byte
  `IRDescriptorTableEntry`) are rewritten from the captured contents then and on every later write. Swapchains
  are offscreen (`Swapchain::create_offscreen`); Present waits for all queues and reads the back buffer.
  FENCE_GET waits until the fence reaches the value the app saw (the app may have reused memory because of it).
  Pipelines that existed before the window are created on first use (HZD has ~800 live, uses a few hundred per
  frame); their creation time is excluded from per-frame CPU time.

File format (`capture.bin`, little endian): `"M4DXCAP1"`, wire version u32, pad u32; then records of
`kind u32, aux u32, len u64, payload`. Kinds (`capture::fmt`): CALL (aux = call id; seq, status, blob count,
extra = heap VA, params, blobs), MEM (region seq, offset, bytes), SNAP (aux = heap type; object seq, offset,
bytes), TEX (`TexHeader` + bytes), FENCE (seq, value), BBID (swapchain seq, index, old resource ID), MARK
(window start / end). Objects are referred to by the seq of the call that created them. `meta.json` has sizes,
timings and the `M4DX_*` environment of the live run. The format follows the wire format: a capture is only
valid for builds with the same `M4DX_WIRE_VERSION` (the replayer warns and tries anyway; v27 and v28 captures
are the same format, v28 only changed the probe, v29 only added unix calls captures don't record; v30 added the
`M4DX_OP_DISCARD` stream op, which older captures simply don't contain, so they replay as before; #193's v29 test
build already emitted it with the same number, so its capture hzd4 replays too). `meta.json` also has the capturing build's `build_id` (from v28).

## Results (M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3; HZD 1728x1117 window, default settings)

| | HZD gameplay (Aloy outdoors, still camera) | HZD settings menu |
|---|---|---|
| live objects at window start | 68,507 (25,330 pipelines) | 3,085 |
| snapshot (contents) | 5.76 GiB in 3.5 s | 1.98 GiB in 0.9 s |
| window, 60 frames | 34,521 calls, 472 MiB of upload writes, 32.5 s (29.9 s diffing) | 9,262 calls, 83 s |
| capture.bin | 7.05 GiB | 2.06 GiB |
| replay wall time (warm) | 4.7 s: setup 1.8 s + 60 frames 2.5 s (~42 ms/frame with PNG readback) | 5.5 s |
| replay, first run of a build | 22 s (357 pipelines created on first use, MSC/Metal caches cold) | 62 s |
| replay max RSS | 3.3 GB | |
| live vs replay images | worst frame 0.006 % of pixels differ by > 8 (max 28, isolated pixels) | bit-identical |
| replay vs replay images | worst 0.006 % (same order) | bit-identical |
| GPU busy, frames 1-59, `--no-images` | 378.4 / 376.9 ms in two runs (-0.4 %); median 6.4 ms/frame | 0.7 ms/frame |

- Determinism: replays of one build are not bit-identical on HZD gameplay: a few hundred isolated pixels per frame
  (at most 0.006 %) differ, the same order as live vs replay. Probably GPU-side ordering of atomics or blending;
  the default tolerance (8) and limit (0.5 % of pixels) sit far above it. The menu is bit-identical.
- GPU time per frame varies by ~2 % mean / 8 % max between runs (GPU clocks); the total over the window by
  < 1 %. Timing runs with images are ~30 % slower and noisier (each readback idles the GPU, which clocks down):
  gate GPU time on `--no-images` runs, images on a separate run.
- Sensitivity check: `M4DX_BARRIERS=none` (known wrong) changes 78-99 % of pixels in every frame;
  `M4DX_SYNC=1` (CPU waits after each submit) shows as +12.5 % GPU busy and fails the gate.
- Bug found on the way: custom write-back heaps are READBACK heaps in M4DX, and HZD fills one on the CPU. With
  only upload heaps diffed, frame 46 of the first gameplay capture drew a garbage mesh (13 % of pixels off) and
  TAA smeared it over the next frames. Readback heaps are now snapshotted and diffed too.

## Limits and known gaps

- GPU addresses stored *inside GPU memory* are not rewritten: ExecuteIndirect argument buffers that patch root
  CBV/SRV/UAV addresses (counted in `summary.json` as `indirect_with_root_patches`), and any shader that reads
  addresses from a buffer. Descriptor heaps and command streams are handled.
- MSAA texture contents are not captured (Metal can't copy them to a buffer); they are usually cleared each frame.
- Only formats with a known texel size are captured (`formats::bytes_per_element`, BC, depth/stencil).
- Committed textures are copied per subresource; placed resources come from their heap's raw bytes, which
  assumes the same GPU and driver lay textures out the same way (same machine). A capture is tied to one Mac.
- The replay serialises calls in the captured order on one thread (lists encoded at Close are encoded in that
  order) and waits for all queues at each Present: frames don't overlap, so GPU times are per frame in isolation,
  not the live run's pipelined frame time. Per-commit GPU times are comparable between builds.
- Changes to the PE side are not exercised (the capture holds its output). A change to the wire format needs a
  new capture.
- Capture cost: the window runs at a few fps (serialised calls, page diffs, a back-buffer readback and PNG per
  frame). The snapshot is the size of the game's GPU memory (HZD: ~2 GB).
- Determinism: see Results. A PR that adds real nondeterminism (racing queues) shows up as image noise between
  two replays of itself.
- CPU writes made after ExecuteCommandLists but before the GPU runs the work (legal when the work waits on a
  fence signalled later) are recorded at the next submit or CPU signal, i.e. after the submit in replay order.
  Not seen on HZD; if it shows up, diff before GPU-side Signal/Wait too.
- Capture size: see "Quick A/B"; `--pack` compresses. A capture made before 2026-12-24 has no texture layouts.
- MetalFX (DLSS bridge) history isn't recorded: a replay's scaler starts empty. Capture with DLSS off.
