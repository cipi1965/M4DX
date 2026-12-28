<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# HZD popping on Apple8: what the culling kernels compute differently (2026-12-08)

Machines: **M2 Pro 16-core GPU (Apple8), 32 GB, macOS 27.0.1, CrossOver 26.3** and **M5 Max 40-core GPU, macOS
27.2.1, CrossOver 26.3**. Capture: canyon-20261208-1152 (taken on the M2 Pro with main 1be1ea6, 30 frames), replayed
headless on both with one x86_64 m4dx-replay built from fix-popping 29d8bf5 plus the diagnostics of branch
`apple8-cull`.

## Short answer

- HZD's q2 culling kernels compute the same visible instances, fade states and counts on Apple8 as on the M5 Max,
  for identical inputs. Fast-math codegen differences don't flip anything in this capture.
- One field differs: **bit 31 of the visible-list entries** of 026134eb (M4DX hash `feb6265633153e2d`, the
  100016-byte list). The kernel sets it from `WaveReadLaneAt(SV_GroupThreadID.x, WaveGetLaneIndex() - 1) !=
  SV_GroupThreadID.x`, inside the branch that only visible instances take:
  - on D3D12 hardware, and on the M5 Max, a read of an inactive lane returns that lane's register, so the bit is
    always 1;
  - Metal leaves the read undefined, and on Apple8 lane 7 reading an inactive lane 6 gets its own value: bit 31 is
    0 for about 3 of ~610 entries per frame, the same ones in every run.
- The list goes to a READBACK buffer that HZD's CPU reads. If HZD treats bit 31 as a valid or first-of-batch marker,
  the CPU drops or merges those instances. That would match three things:
  - the replay never pops, because the CPU's decisions are recorded in the capture;
  - only Apple8 is affected;
  - the mode changes per launch, because which instance lands in lane 7 next to an inactive lane depends on the
    instance order.
- **Fix (opt-in):** `M4DX_WAVE_READ_HOIST=1`, the DXIL rewrite `WAVE_READ_HOIST` (bit 30) in
  tools/dxilconv/dxilconv-unix.patch. A `WaveReadLaneAt` whose value and lane index can be computed in the entry
  block (thread IDs, lane index, constants, math on them) moves to the entry block, where every lane of the wave is
  still active. Every lane then reads what the source lane computed, as on D3D12 hardware. It needs a libdxilconv
  built from this patch (`M4DX_DXILCONV_PATH`).
- **Whether it fixes the live popping is not yet known:** the live A/B on the M2 Pro is pending.

## Evidence

Replay diagnostics, on branch `apple8-cull`, opt-in:

- `M4DX_SDIAG_SNAP=<dir>:<frames>` (+ `M4DX_SDIAG_SNAP_CS=<hash>`): GPU copies, in the same encoder, of every input
  of each culling dispatch (pre-state) and of FadeStates / the list (post-state).
- `M4DX_DIAG_METALLIB=<hash>:<path>`: one shader's metallib from a file.

CPU models of both kernels (numpy, float32, source order) reproduce the M5 Max GPU exactly: every thread's FadeStates
byte and every list entry, in every dispatch of frames 2-27. In this capture no decision lies within 1e-5 (relative)
of its threshold.

Snapshots compared between the two GPUs:

| | result |
|---|---|
| Instances, Objects, Lods, Setups, Matrices, Streaming, CBVs, FadeStates (pre and post) | identical, all dispatches |
| Hi-Z pyramid | mips 0-2 differ by up to 0.1 % (f16-quantised depth, rendering ulps); mips 3-5 mostly equal |
| visible lists, multiset without bit 31 | identical, all 30 frames, every run |
| bit 31 of the 026134eb list | ~3 entries per frame differ (lane 7, lane 6 inactive) |
| other readbacks | ulp-level float differences |

Replay runs:

- The M2 Pro is deterministic across 6 base runs.
- A variant with fast-math flags stripped from the AIR (and non-fast fmin/fmax/sqrt) still differs in bit 31.
- Hoisting the shuffle in the AIR (`M4DX_DIAG_METALLIB`), or with the DXIL rewrite (`M4DX_WAVE_READ_HOIST=1`),
  makes the M2 Pro lists byte-identical to the M5 Max's, bit 31 included, in 2 of 2 runs each.
- On the M5 Max the rewrite changes nothing.

The hzd4 lead, the M2 Pro's frame-56 count of 676 against 740, did not reproduce on this capture. Counts match in
every frame here.

## Addendum, 2026-12-28

- The live runs of 8 December were clean without the rewrite, so it was not the cause of that popping (a libdxilconv
  without the typed-buffer pad was, NOTES.md). The rewrite was not merged then; it is now, still opt-in.
- The fault is not limited to Apple8. `wave-inactive` (tests/typed/wave_inactive.hlsl), M5 Max 40-core GPU, macOS
  27.2.1: 124 of 128 reads of an inactive neighbour lane are wrong without the rewrite, 0 with it. HZD's own shader
  gives the right bit there, because its code is compiled differently.
