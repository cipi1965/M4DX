<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# The app thread: PE-side recording and PE→unix calls (2026-12-06)

Machine: M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3. Default mode (`M4DX_ENCODE_ASYNC` unset = queue mode).

## HZD's per-frame call mix (captures hzd3, hzd4; 60 frames each)

Unix calls per frame (the captures were taken encoding at Close; in queue mode LIST_ENCODE, LIST_RELEASE and
ALLOCATOR_RESET don't happen, the allocator has no unix handle):

| call | hzd4 | hzd3 |
|---|---|---|
| FENCE_GET (GetCompletedValue) | 333 | 350 |
| LIST_ENCODE / LIST_RELEASE / ALLOCATOR_RESET (Close mode only) | 57 each | 57 each |
| QUEUE_SIGNAL | 22 | 22 |
| QUEUE_SUBMIT (ExecuteCommandLists) | 15 | 15 |
| QUEUE_WAIT | 6 | 6 |
| BUFFER_VIEW_CREATE | 3.6 | 3.1 |
| FENCE_WAIT (CPU blocks on a fence) | 2.3 | 2.6 |
| Present, buffer create, release | ~1 each | ~1 each |

Command-stream records per frame (hzd4): 57 lists, ~1.1 MB of stream (19.5 KB per list): SetRootTable 4,342,
SetPipelineState 1,546, IASetVertexBuffers 1,414 (1-3 views; 528-byte records, 66 % of the stream bytes),
IASetPrimitiveTopology 1,414, IASetIndexBuffer 1,286, DrawIndexedInstanced 1,286, DrawInstanced 128, barrier
entries 925, OMSetStencilRef 329, SetRootSignature 292, OMSetRenderTargets 139, Dispatch 132, viewports/scissors
125 each, discards 118, SetDescriptorHeaps 44, copies ~48, clears 26, queries 14. No root constants or root
CBV/SRV/UAV at all. Descriptor writes never reach the unix side, so captures can't count them.
Scripts: tools/replay/census.py, tools/replay/callseq.py (per-frame call order: the 27-list ECL of ~820 KB is the
frame's last; a queue Wait precedes it and another Wait starts the next frame).

## Costs (tests/cpubench, `cpubench.exe 100`, in a test bottle)

ns per call, main 9bf7b2f:

| call | ns |
|---|---|
| SetGraphicsRootDescriptorTable, SetPipelineState, topology, IB, Draw*, stencil ref, root signature | 4.5-7 |
| IASetVertexBuffers (2 views) | 21.6 (11.4 with in-place records) |
| RSSetViewports / RSSetScissorRects (1) | 18.8 / 16.4 (9.6 / 8.2) |
| OMSetRenderTargets (1 RT + DS) | 13-18 |
| ResourceBarrier (3 transitions) | 48 |
| CopyDescriptorsSimple (1 or 8) | 6-8 |
| CreateConstantBufferView | 4.4 |
| CreateShaderResourceView (texture, cached view) | 102-115 |
| GetCompletedValue (one unix call) | 43-51 |
| CPU Fence::Signal | 610-710 |
| ExecuteCommandLists (1 list, ~20 KB) | ~2.4-3.4 µs |
| CommandQueue::Signal | 0.2-0.3 µs |

An HZD-like frame (57 lists, 1,420 draws, 4,000 descriptor copies, the census mix) records in **0.14 ms**
(0.117 ms with in-place records); 340 GetCompletedValue cost 0.015 ms; 15 ECL + 22 Signal ~0.05 ms. A unixlib call
under Wine/Rosetta costs ~45-50 ns, so batching or shared-memory fence polling would save < 0.02 ms per frame.
**The PE side and its unix transitions cost ~0.2 ms per frame of app-thread time: not where the live gap is.**

## Where the app thread does block: queue Wait drains

In queue mode, `ID3D12CommandQueue::Wait` drains the queue's submit thread before it encodes the GPU wait on the
caller's thread (queued waits deadlocked a vkd3d test). HZD calls Wait ~6 times per frame on its submitting
thread; in the replay all of them are for values the fence has already reached, so the drain is pure blocking:
the caller waits for the submit thread to finish encoding everything queued before (e.g. the previous frame's
27-list call). `M4DX_WAIT_SKIP_REACHED=1` returns at once when the value is already reached (no drain, no GPU
wait; exact, since event values only go up and a rewind is decided at its own Signal call).

hzd3 replay, `--no-images`, ABBA 8+8, median of per-run medians over frames 5-59 [range]:

| | caller-thread unix time (bridge ms) | queue Wait ms | GPU span ms | GPU busy ms | CPU ms/frame |
|---|---|---|---|---|---|
| default | 0.547 [0.444-0.619] | 0.394 (6.1 calls) | 9.136 [8.875-9.367] | 5.390 [5.271-5.571] | 9.300 |
| `M4DX_WAIT_SKIP_REACHED=1` | 0.122 [0.111-0.145] | 0 (6.1 skipped) | 8.928 [8.753-9.355] | 5.339 [5.279-5.519] | 9.085 |

Images identical within the replay's noise (worst 0.0069 % of pixels). Live, the saving depends on how far the
submit thread lags at each Wait; it needs an M4/M2 Pro A/B.

## Left alone

- Trimming the fixed-size records (vertex buffers 528 B, viewports 400 B, scissors 272 B) to their used part:
  stream 1.1 → ~0.4 MB/frame, saving ~0.03 ms of recording and ~0.02 ms of the ECL stream copy per frame; needs
  a wire change in the decoder (`read_partial`) for little.
- Zero-copy ExecuteCommandLists (streams owned by the allocator instead of copied by the submit): ~20 µs/MB,
  ~0.02 ms per frame; changes stream lifetime rules.
- Shared-memory fence polling: GetCompletedValue is already ~50 ns.
