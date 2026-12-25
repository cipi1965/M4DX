<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Four kinds of lost wait: are they real, do games hit them, what does the fix cost (2026-12-25)

A review of `sync-fuzz` (research/sync_fuzz.md, 6d78966), which claims three kinds on main 6aa486a besides the one fixed by #356. All three are
real by the documentation. The review found a fourth, between ExecuteCommandLists calls. **None of the four was found in a captured game frame, and
nothing here explains Returnal's GPU faults.**

Machine for every number: M2 Pro, 16-core GPU, macOS 27.2.1. "Measured" = run on the GPU or counted in logs; "derived" = computed from the recorded barriers.

| kind | D3D12 demands the order | Metal guarantees main's way | wrong on this GPU | in the captures | cost of the fix (GPU) | recommendation |
|---|---|---|---|---|---|---|
| 1 written, then read in one pass (`INPASS_SPLIT`) | yes | no | yes, 300 of 300 | no | none measurable | **default on** |
| 2 read, then written in one pass (`PASS_WAR`) | yes | no | yes, 50 of 50 | no | none measurable (after a change made here) | **default on**, with 1 |
| 3 two transitions, nothing between (`SYNC_CHAIN`) | yes | no | not seen | no | 0 to 0.4 % | **opt-in** for now |
| 4 new: from one ExecuteCommandLists call to the next (`ECL_WIDE`) | yes | no | yes, 40 of 40 | no | none measurable | **default on** |
| #356, copy at the end of a list (`COPY_TAIL`) | yes | no | yes (NOTES.md) | not looked for here | none measurable | **default on** |

Before a default changes: one run of each game with the four recommended switches, because only recorded frames were tested. `PASS_WAR` and `INPASS_SPLIT` belong together: neither is complete without the other. `SYNC_CHAIN` is the first thing to try when a game shows
odd pixels, and should become a default if any GPU is seen getting that case wrong.

## What the two APIs say

D3D12
- [Using resource barriers](https://learn.microsoft.com/en-us/windows/win32/direct3d12/using-resource-barriers-to-synchronize-resource-states-in-direct3d-12):
  a barrier tells the driver to "synchronize multiple accesses to the memory in which a resource is stored"; before and after states of consecutive
  calls must agree; an array of barriers behaves as one call per element, in order.
- [Enhanced barriers specification](https://github.com/microsoft/DirectX-Specs/blob/master/d3d/D3D12EnhancedBarriers.md), on the old ones: "App developers
  must assume that a State Transition Barrier will flush all preceding GPU work potentially-using StateBefore, and block all subsequent GPU work
  potentially-using StateAfter until the barrier is completed."
- The same document, "Sequential Barriers": adjacent barriers on one subresource without commands between them "behave as though all SyncBefore and
  SyncAfter bits are bitwise combined." And "Multiple barriers on the same subresource must function as though the barriers complete in queued order."
- The same document: "D3D12 requires a full finish and flush of all GPU work at `ExecuteCommandLists` completion."

Metal 4
- [barrier(afterQueueStages:beforeStages:visibilityOptions:)](https://developer.apple.com/documentation/metal/mtl4commandencoder/barrier(afterqueuestages:beforestages:visibilityoptions:)):
  waits for work "prior to the current command encoder"; "Don't use this method for synchronizing resource access within the same pass."
- The same page: "A barrier orders work, not other barriers. Metal doesn't guarantee that two barriers combine through a stage that they share, unless
  work in that stage runs between them and both barriers apply to that work."
- [Synchronizing stages within a pass](https://developer.apple.com/documentation/metal/synchronizing-stages-within-a-pass): "Metal doesn't support intrapass
  barriers that wait for the tile or fragment stages on devices that have a tile-based deferred rendering (TBDR) architecture, such as Apple silicon
  GPUs." If a fragment shader needs another fragment's result, "start a new render pass and synchronize them with a barrier."

## 1. Written as UAV by a draw, read by a later draw of the same pass

- **D3D12 demands it**: UNORDERED_ACCESS to PIXEL_SHADER_RESOURCE between two draws is a plain transition (quote above).
- **Metal**: main keeps the pass open and encodes a Fragment to Fragment encoder barrier, which Apple says isn't supported on these GPUs.
- **main loses it**: 300 of 300 runs wrong on this Mac (the other agent's measurement, not repeated). The M5 Max result in research/inpass_split.md was luck,
  not a guarantee.
- **The fix** (`M4DX_INPASS_SPLIT=1`) ends the pass, which is what Apple's page tells you to do. Complete in the order check.

## 2. Read by a draw, written as UAV by a later draw of the same (continued) pass

- **D3D12 demands it**: the same rule, PIXEL_SHADER_RESOURCE to UNORDERED_ACCESS.
- **Metal**: the queue barrier M4DX adds covers earlier encoders only, never the pass's own draws.
- **main loses it**: 50 of 50 runs wrong for four reduced programs (the other agent's measurement).
- **The fix** (`M4DX_PASS_WAR=1`) ends the pass at the first draw that may write UAVs. It had a gap: when a vertex shader writes a UAV that earlier draws
  of the pass had read as index buffer, the pass went on. Fixed here.
- It also cost more than it had to: in HZD it put an extra barrier into the G-buffer pass, +2.07 % +- 0.16 GPU work a frame, for a pass that never had to end. That barrier
  orders nothing here (Apple: no fragment waits within a pass). Removed; now -0.07 % +- 0.09.
- **Use it only together with `M4DX_INPASS_SPLIT=1`.** A pass whose draws already wrote UAVs is left to that switch, so `PASS_WAR` alone is incomplete.

### Two more cases of kind 2, missed by all the switches (found by the vertex UAV agent's programs)

Both are legal D3D12, main loses both by Apple's rules, and the check was right. Neither needs a new switch.

| | seed 130010 (`FUZZ_VERTEX=1`) | seed 8945 (`FUZZ_VERTEX=2`) |
|---|---|---|
| reduced | a vertex shader reads buffer B; B goes NON_PIXEL -> COMMON; in the same pass a vertex shader writes B | a pixel shader only reads UAV B; another buffer goes UAV -> constant buffer; UAV barrier; in the same pass a pixel shader writes B |
| D3D12 demands it | yes: "All buffer resources [...] are implicitly promoted from D3D12_RESOURCE_STATE_COMMON to the relevant state on first GPU access", UNORDERED_ACCESS included, so no second barrier is needed, and the one there orders the read before it | yes: a UAV barrier means "all read or write UAV accesses to a particular resource must complete before any future read or write UAV accesses"; only read-read is exempt |
| Metal | nothing orders vertex work within a pass here but ending it | no fragment waits within a pass |
| why it was lost | `PASS_WAR` looked for UNORDERED_ACCESS as the after state only | the pass is kept for both barriers together, and the note "a later writer ends the pass" was made for the transition only |
| fix | `M4DX_PASS_WAR=1` treats COMMON (and STREAM_OUT) like UNORDERED_ACCESS | the UAV barrier makes the note too, with `M4DX_PASS_WAR=1` or `M4DX_INPASS_SPLIT=1` |
| missing order without / with the fix, both models | yes / no | yes / no |

(Quotes: the resource barriers page linked above.) Test `sync_fuzz_order_in_pass` holds both programs: each fails with the fix taken out and passes with it.

On the GPU (measured, test `pass_war_on_the_gpu`, 40 runs each, wrong runs; two controls 0 of 40 everywhere):

| | main's defaults | first four switches, before this fix | all five, with it |
|---|---|---|---|
| vertex shader reads, buffer to COMMON, vertex shader writes | **40** | **40** | 0 |
| the same, to UNORDERED_ACCESS | 40 | 0 | 0 |
| pixel shader reads UAV, another transition pending, UAV barrier, pixel shader writes | **40** | **40** | 0 |
| the same without the other transition | 40 | 0 | 0 |

In the captures only the notes grow (HZD: 54 more candidates in 10 frames); no pass ends that didn't before, and the barriers are the same as before the fix, apart from
a few between calls that vary from run to run with the defaults too. So the costs below, measured before it, still hold (derived from the pass logs, not measured again).

## 3. Two transitions with no work between them

- **D3D12 demands it**: the first transition finishes the write, the second begins after the first, so the reader in the last state comes after the
  write. The enhanced barrier text says so outright; the documentation of the old barriers only implies it by "in order".
- **Metal**: main encodes write -> middle state's stages and middle state's stages -> reader. With no work in the middle, Apple documents that the two don't combine.
- **main loses the guarantee. Not seen going wrong**: dispatch -> (pixel) -> vertex shader encoded main's way was right in 40 of 40 repetitions
  (`bench/relaybarrier.m`; same GPU time as the direct barrier, 4.272 ms).
- **The fix** (`M4DX_SYNC_CHAIN=1`) repeats the unmet wait in the next transition. It had a gap: with transitions of single subresources, one for
  mip 1 wiped what was remembered for mip 0. Fixed here, test `chain_subresources`.

## 4. New: rendered in one ExecuteCommandLists call, read by a vertex shader in the next

- **D3D12 demands it**: the transition at the end of call N holds for call N+1.
- **M4DX**: waits still pending when a call ends aren't encoded; the barrier between calls is to cover them. That is an encoder, nearly always empty, with
  "All before compute" at its start and "compute before All" at its end: two barriers meeting in a stage without work, the documented non-guarantee.
- **The pattern goes wrong** (measured, `bench/relaybarrier.m`, 6 pairs of passes, 40 repetitions):

| | wrong repetitions | GPU ms |
|---|---|---|
| render -> vertex shader, direct barrier | 0 of 40 | 4.270 |
| render -> vertex shader, M4DX's barrier between calls | **40 of 40** | 4.187 |
| the same, over two commits | **40 of 40** | |
| either of its two barriers naming all stages, or both | 0 of 40 | 4.270 |
| M4DX's barrier with one dispatch in the encoder | 0 of 40 | 4.285 |
| render -> pixel shader, dispatch -> vertex shader, vertex -> vertex, M4DX's barrier | 0 of 40 | |

- **The M5 Max loses more cases** (same program, measured by the M5 Max session; Apple M5 Max 40-core GPU, macOS 27.2.1, 6 pairs, 40 repetitions, loop 300;
  wrong repetitions, median GPU ms):

| M5 Max | direct barrier | M4DX's barrier between calls | both barriers wide |
|---|---|---|---|
| render -> pixel shader | 0, 1.486 | **37 of 40**, 1.430 | 0, 1.472 |
| render -> vertex shader | 0, 1.442 | **40 of 40**, 1.417 | 0, 1.448 |
| vertex -> vertex shader | 0, 0.578 | **37 of 40**, 0.564 | 0, 0.578 |
| dispatch -> vertex shader | 0, 1.550 | 0, 1.508 | not run |

  The render rows give the same over two commits. One wide barrier of the two is enough there too (render -> vertex: 0 of 40 each), and so is a dispatch in the
  encoder. Two transitions with no work between them (section 3), dispatch -> vertex shader: 0 of 40 with and without the fix.
  Render -> pixel shader is the common case in games, so a clean result on an M2 Pro says nothing about newer GPUs.
- **M4DX's own encoding loses it for pixel shaders on both Macs** (`ecl_barrier_on_the_gpu`, main ced4609 + #359 + #360 on the M5 Max, this branch on the M2 Pro, both macOS 27.2.1;
  wrong of 100 runs with today's defaults). The writer is in one call, the reader in the next:

| | M5 Max | M2 Pro |
|---|---|---|
| **draw to a target, target to PIXEL and NON_PIXEL, a pixel shader reads** | **98** | **100** |
| the same transition at the start of the next call | 0 | 0 |
| target to PIXEL only, a pixel shader reads | 0 | 0 |
| a pixel shader writes X (UAV), X to NON_PIXEL, a vertex shader reads | **98** | **100** |
| X to PIXEL and NON_PIXEL, a pixel shader reads | **41, 18** (two runs) | **90** |
| no barrier at all, a pixel shader reads | **44** | **95** |
| X to PIXEL only, a pixel shader reads | 0 | 0 |
| a dispatch writes X, a pixel shader reads | 0 | 0 |
| writer and reader in one call or one list, X or the target to PIXEL and NON_PIXEL | 0 | 0 |

  With `M4DX_ECL_WIDE=1` all of them are 0 on both. So the plain Metal program above, which had render -> pixel shader right on the M2 Pro, doesn't show everything M4DX does.
  One more case of the test needs `M4DX_INPASS_SPLIT` (section 1): a pixel shader writes X, X to PIXEL, and a second draw to the same target reads it in the same call: 100 of 100
  wrong on the M2 Pro without it, 0 with it. With all four switches every case is right on the M2 Pro.
  In the recorded frames of five games no read is lost this way ("Kind 4 with pixel shader readers" below).

- **main loses it** (measured through M4DX's own encoding, test `ecl_barrier_on_the_gpu`): a pixel shader writes X, X goes to NON_PIXEL_SHADER_RESOURCE, next call: a vertex
  shader reads X. **40 of 40 runs wrong; 0 of 40 with `M4DX_ECL_WIDE=1`.** Written by a dispatch instead, or both in one call: 0 of 40 either way.
- **When it matters**: only if the transition is in the earlier call and the first vertex shader read in a later one, with the GPU still busy. A transition at the
  start of the reading call gets a direct barrier.
- **The fix**: `M4DX_ECL_WIDE=1` (new, opt-in): both barriers name all stages. The barrier M4DX puts at the end of a list encoded on its own had the
  same shape and is covered too; that one never appears in the logs below.
- The order check can't see this kind: it looks at one call at a time.

### The same shape elsewhere in M4DX

Metal's rules used here: a consumer barrier holds for "the current command encoder, and future command encoders on the same command queue"; a producer barrier covers the
current encoder "(and prior encoders)"; "A fence update or a fence wait in that stage counts as work". So a barrier that names the reader's stage itself is enough, even in an empty encoder.

**MetalFX's scaler (DLSS bridge, `upscale.rs`)** has an encoder before and after it with `All -> Dispatch|Blit`, `Dispatch|Blit -> All`, usually without a copy.
- *Drawn before the scaler, read by a vertex shader after it*: already right. The encoder before the scaler begins with a full `All -> All` consumer barrier (`Sync::transfer`), which also
  holds for the scaler and everything later. In the same list the reader gets a direct barrier as well.
- *Written by the scaler, read after it*: the encoder after it covers the scaler's Dispatch and Blit work directly. But MetalFX also opens a machine learning encoder (compute, compute, machine
  learning, compute; M2 Pro, macOS 27.2.1, read off its public Metal calls), and Apple doesn't say which one writes the output. In the same list a direct `All` barrier follows; if the reader is in a
  later list, no other barrier names that stage. So there is no documented guarantee, and with `M4DX_ECL_WIDE=1` both encoders now name all stages.
- `scaler_barriers` (in `cargo test`) checks the encoding and fails if MetalFX's last encoder is no longer a compute encoder.
- On the GPU (`scaler_on_the_gpu`, real MetalFX, 1024x1024 to 2048x2048, measured): 8 cases (the two above, vertex shader in the same list, the next list, the next call), 40 runs each:
  **0 wrong with main's defaults** and 0 with the four suggested switches. So this is a missing guarantee, not a seen fault.

Read for the same shape, nothing to change (from the code, not run):

| where | why it is right |
|---|---|
| copies, UAV clears (also staged), resolves, query writes and resolves, occlusion kernels, ExecuteIndirect preparation, WriteBufferImmediate, predication | `All -> All` at the start, and always a copy, dispatch or draw in the encoder |
| their second encoders (`copy_stage2`, `copy_bc2`, `copy_fmt2`, `clear_uav_stage2`) | an `All -> All` barrier of their own |
| render target and depth clears without a draw | the pass's own barrier names the vertex-side stages itself; also covered by the order check |
| the call barrier left open for the first list (`M4DX_ENC_FOLD`), end-of-list barrier | covered by `M4DX_ECL_WIDE=1` |
| present, simulated 3D, `M4DX_STEREO_COMPARE`, `M4DX_PRESENT_VERIFY` | `All -> All` at the start of every encoder that reads game contents |
| real 3D: descriptor and texture copies (`stereo_sbs.rs`), snapshots (`stereo_cut.rs`) | `All -> Blit` or `Dispatch`, then back to `All`, but always with work in that stage |
| timestamps | the empty encoder before a resolve updates a fence, which counts as work; the others contain a stamp, a fill or a copy |
| clears of new textures, frame capture, debug reads | a queue of their own, ordered by events or a wait on the CPU |
| `M4DX_SIGNAL_FLUSH=1` (experiment, off) | an empty encoder, but nothing relies on it |

## Order check (derived, offline, 3000 programs, 58,696 commands)

"Measured" model: barriers as this repo measured them. "Documented" (`FUZZ_DOC=1`, new): barriers combine only through work, as Apple writes.

| switches on | programs with a missing order: measured / documented |
|---|---|
| none (main) | 353 / 242 |
| `COPY_TAIL` / `SYNC_CHAIN` / `PASS_WAR` / `INPASS_SPLIT` alone | 101/101, 325/214, 313/202, 301/191 |
| all but `COPY_TAIL` / `SYNC_CHAIN` / `PASS_WAR` / `INPASS_SPLIT` | 242/132, 14/14, 32/32, 45/45 |
| all four | 0 / 0 |

All four, other seeds: 0 of 190,000 before the `PASS_WAR` change above (160,000 of them in both models), 0 of 90,000 after it (30,000 in both).
With the two later fixes: 0 of 100,000, 0 of 150,000 with vertex shaders that write UAVs (`FUZZ_VERTEX=1`) and 0 of 150,000 with constant buffers as well (`FUZZ_VERTEX=2`), all in both
models. Main's defaults fail 496 and 654 of 3000 in those two sets. So each switch is needed, together they are complete for what the test generates, and none
adds a loss: they only add waits or end passes.

## Do games do this?

Six captures, 10 frames each (`satisfactory` is its main menu), replayed on the CPU with pass logs. `tools/replay/order_census.py` rebuilds the Metal order from
the log and checks every pair of transitions of a resource in a call, also through chains. It isn't blind: with one queue barrier in 20 or 40 taken out of the log
it reports losses (tried on HZD, Artisan and two of the Satisfactory captures). It is coarser than the order check: whole resources instead of subresources, and for copies it takes M4DX's
word that their byte ranges don't overlap (Hellblade and Satisfactory have many such copy chains).

| | 1 in-pass write, read | 2 in-pass read, write | 3 chain | 4 between calls, known readers |
|---|---|---|---|---|
| HZD | 2 splits in 10 frames, transitions of other resources | 120 candidates, no pass ended | waits added, 0 orders missing | 0 |
| Hellblade | 0 | 0 | waits added, 0 missing | 0 |
| Artisan | 0 | 90 candidates, no pass ended | waits added, 0 missing | 0 |
| Satisfactory menu, first save, megabase | 0 | 0 | waits added, 0 missing | 0 |
| Returnal pass log | 0 | 0 | 0 missing | not known |

- **Render passes per frame don't change** with any switch in any capture.
- `SYNC_CHAIN` does add waits in every game, but for each of them the order was there already through another barrier or nothing was written. Most are read -> render
  target -> read of one texture; in Satisfactory also copy destination -> indirect arguments (1 a frame, only together with `COPY_TAIL`). No index buffer.
- Kind 4: every capture ends calls with such a wait pending (394 to 813 in 10 frames; Hellblade 317), and Artisan's vertex shaders read 30 times a frame what an earlier call rendered. In every
  known case a direct barrier came in between. Not known: in Satisfactory 42 to 65 % of the vertex shader draws have bindings M4DX doesn't resolve.
- **Returnal** (`out/m3vm4/returnal/retdump-5.passlog`, 24 Dec, main 9fa2ae5). The whole log has one draw that writes UAVs, alone in its pass, so kinds 1 and 2 don't happen.
  In its last 2,035 calls, 0 missing orders. 1,240 of those calls end with a render -> vertex wait pending and 89 % of the barriers between calls are empty, so
  kind 4 is *possible*; the log doesn't say what vertex shaders read. It would give a vertex shader old texture contents, not a null address, unless
  the game computes addresses or indices from it. **No link to the faults is shown.**
- No missing order was found on indirect arguments, index, vertex or constant buffers in any of these logs (transitions into and out of such states are among the pairs checked: 20 to 390
  per capture, 297 in the Returnal part). Descriptors aren't resources with barriers, so this says nothing about them.

## Cost

Frame replay on the GPU (measured, 25 Dec 2026): 10 recorded frames looped, all arms of a capture in one series, blocks in random order, 6 runs per arm (HZD 8, Hellblade 7), 95 % intervals of the
difference to main's defaults, in GPU cycles per frame.

| capture (Mcycles a frame) | off again | `COPY_TAIL` | `SYNC_CHAIN` | `ECL_WIDE` | first four | all five |
|---|---|---|---|---|---|---|
| HZD (27.2) | -0.04 +- 0.08 | +0.17 +- 0.24 | -0.05 +- 0.27 | -0.13 +- 0.34 | +0.18 +- 0.15 | +0.19 +- 0.09 |
| Artisan (19.3) | +0.04 +- 0.16 | -0.06 +- 0.45 (ms) | **+0.44 +- 0.20** | +0.09 +- 0.35 | +0.07 +- 1.33 | **+0.56 +- 0.11** |
| Satisfactory menu (19.3) | -0.11 +- 0.18 | +0.01 +- 0.22 | +0.03 +- 0.13 | +0.05 +- 0.19 | -0.04 +- 0.23 | -0.02 +- 0.15 |
| Satisfactory first save (20.9) | -0.11 +- 0.31 | -0.19 +- 0.32 | -0.14 +- 0.23 | -0.09 +- 0.21 | -0.12 +- 0.22 | -0.05 +- 0.32 |
| Satisfactory megabase (31.5) | +0.06 +- 0.35 | -0.02 +- 0.29 | +0.05 +- 0.37 | 0.00 +- 0.31 | +0.04 +- 0.38 | -0.11 +- 0.32 |
| Hellblade (13.9) | +0.01 +- 0.13 | +0.02 +- 0.09 | +0.04 +- 0.10 | -0.05 +- 0.09 | -0.18 +- 0.34 | -0.04 +- 0.09 |


The four suggested defaults together (`COPY_TAIL`, `INPASS_SPLIT`, `PASS_WAR`, `ECL_WIDE`, without `SYNC_CHAIN`), a series of their own, 8 runs per arm (measured, 25 Dec 2026). Noisier than the
table above for HZD, Artisan and the megabase (other jobs on the Mac), so it says "no more than about", not "zero":

| capture | off again, GPU cycles | the four, GPU cycles | the four, CPU instructions |
|---|---|---|---|
| HZD | +0.03 +- 0.85 % | +0.10 +- 0.41 % | +0.56 +- 0.28 % |
| Hellblade | +0.05 +- 0.11 % | +0.08 +- 0.21 % | +1.22 +- 0.09 % (cycles +1.33 +- 0.91 %) |
| Artisan | +0.27 +- 0.53 % | +0.47 +- 0.59 % | +0.05 +- 0.25 % |
| Satisfactory megabase | +0.05 +- 0.91 % | +0.19 +- 0.73 % | +0.16 +- 0.37 % |

Pictures differ from main's no more than between two runs of main (megabase 0.085 against 0.081 % of the pixels), encoders a frame are unchanged. Outside Hellblade the CPU cycles are too noisy to use.

- `PASS_WAR` alone: HZD -0.07 +- 0.09, Artisan +0.07 +- 0.15. `INPASS_SPLIT` alone: HZD +0.06 +- 0.22. In the other captures neither switch does anything (no event in the pass log),
  so their cost there is 0 by construction and wasn't measured alone.
- HZD: `COPY_TAIL`, `SYNC_CHAIN` and `ECL_WIDE` come from a first series with 9 arms, the rest from a second one after the `PASS_WAR` change.
- Artisan's 0.4 to 0.6 % is one more barrier a frame, for an order that was already there. That is the price of `SYNC_CHAIN` not knowing it.
- Hellblade was measured twice; the first series was disturbed (+- 7 %) and isn't used.
- **CPU**: all five together +0.4 to +1.1 % instructions a frame of the whole process (replayer included), no difference in CPU cycles above the noise (+- 1 to 4 %). Hellblade costs
  more: +2.0 % instructions, +2.2 +- 2.0 % cycles, half of the instructions from `COPY_TAIL`. This is the one
  cost that isn't zero.
  Render passes, encoders and commits a frame are unchanged. Wrong predictions of helper chunks rise a little in Satisfactory (8.3 to 9.3 a frame in the first save, 9.4 to 10.0 megabase),
  because the state handed from list to list now holds more; that didn't show in time here, but should be watched where the CPU is the limit.
- **Pictures** equal in every arm and capture: about as many pixels differ from main as between two runs of main (HZD at most 0.002 %, 0.001 % between runs of main; megabase 0.07 to 0.14 % against 0.13 %).

## The tests

- `cargo test` now runs with the shipped defaults. `sync_fuzz_order` turns the switches on and must find 0; `sync_fuzz_order_default` holds the
  known failures of the defaults (353 of 3000) and fails if that number changes either way. 81 passed, 5 ignored (GPU). `pacer_caps_rate`
  fails on a busy Mac (timing, not touched here).
- Tests switch render target compression off: which textures are compressed depended on a profile file left by an earlier run of a program of the same name,
  and the check then reported a false loss (Metal's whole-texture copy is recorded twice).
- **The memory fault**: the upload window never let memory be reused, at least 1 MB per program until the GPU ran out. The fix (reuse at once) is right because those command buffers
  are never committed. Added: autorelease pools, and a stop at 512 MB.
- **GPU runs after that review** (45 s each, all five switches on): no GPU error, at most 74 MB allocated. Before the `PASS_WAR` change 2,131 programs, after it 2,504, 3 runs each:
  **no wrong result that a missing wait explains.** Five programs don't count: they give varying results (2 to 31 of 4,096 words) even with one command at a time and an idle GPU
  between commands (47 of 48 repeats; two control programs 0 of 20). All five have a multisampled draw whose pixel shader reads, changes and writes a UAV, as only 3 % of
  the programs do. Why the GPU does that wasn't looked into. Because of them the test ends as failed.
- Main's defaults were not run through `sync_fuzz_gpu`.

### Kind 4 with pixel shader readers

Counted on the M2 Pro (derived on the CPU, 25 Dec 2026): the seven captures replayed with a pass log that names what each draw's shaders may read and write, against a model in which barriers combine only through work.
The 15 cases of `ecl_barrier_on_the_gpu` are the control: exactly the four that lose the wait between calls on the GPU count as lost (the fifth failing one is kind 1, inside one pass).

| capture | drawn, moved to a state with NON_PIXEL in an earlier call, read by a later call's draw (a frame) | no barrier at all (a frame) | lost |
|---|---|---|---|
| HZD | 12.0 | 0.9 | 0 |
| Hellblade | 20.3 | 9.0 | 0 |
| Artisan | 59.0 | 15.0 | 0 |
| Satisfactory menu / first save / megabase hub / walkway | 1.2 / 7.0 / 28.8 / 24.3 | 0 | 0 |

- Games do use the pattern; none of them loses the wait. Another resource's barrier, usually in the reading call, or a copy covers it. `PIXEL` alone is right because that transition stays in the writer's pass, which
  then ends with a producer barrier; with `NON_PIXEL` the pass ends without one.
- Two reads a frame in Satisfactory's saves, one of them, by its size, the final picture on its way to the window, have a single barrier between writer and reader: the writer's own end barrier. A change that removes barriers can open them.
- Returnal's log: no pixel shader read is lost by Apple's rules (0 of 63,556 possible pairs). For 25,806 pairs with a vertex shader the log can't tell whether the shader reads the texture.
- Limits: ten still frames per game, whole resources, no waits between queues. So this shows that these scenes are right, not that no game is wrong. `M4DX_ECL_WIDE=1` as the default is a
  correctness fix without a known visible fault behind it.

## Not covered

- The cost of the wider barriers around the scaler: no capture has an upscale in it.
- No game was run. Ten still frames per game are few; a loading screen or a cut scene can do other things.
- Copy and compute queues, partial aliasing, predication, parallel chunks (`M4DX_QUEUE_THREADS` > 1), render target compression copies.
- Other GPUs: kind 4 is measured on the M2 Pro and the M5 Max (section 4), not on an M4 (`bench/relaybarrier.m`, under a minute).
