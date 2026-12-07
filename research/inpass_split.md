<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# UAV barriers inside a render pass: M4DX_INPASS_SPLIT (2026-12-07)

research/m3vm4_sync.md (`ip`) found that a barrier between two draws of one render pass doesn't make one
pixel's UAV writes visible to another pixel of a later draw, with classic `memoryBarrier` or MTL4 encoder
barriers. M4DX keeps some D3D12 barriers inside an open pass (`Sync::in_pass`, and the queue barriers of a pass
continued from the previous list, `Interp::adopt_carry` / `Sync::carry_in`). This note answers: when does M4DX
do that, how often HZD does it, and whether it gives wrong results through D3D12.

All numbers: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**, main 000a3f5, `m4dx-replay --uav-barriers`.

**Short answer.** HZD keeps one such barrier per frame and it is harmless: in the G-buffer pass, no draw writes
a UAV. A D3D12 test shows wrong results on main in one of seven cases: a write after read at another pixel,
in a pass continued from the previous list. There M4DX puts only queue barriers into the pass, and those don't
order the pass's own draws. In the other cross-pixel cases M4DX's in-pass encoder barrier gave correct results,
although syncbench `ip` fails natively on the same machine. `M4DX_INPASS_SPLIT=1` (opt-in) splits the pass
wherever that matters. It fixes the test, and on HZD it changes nothing: same encoders, same images, GPU busy
within noise.

## When M4DX keeps a barrier inside the pass

A D3D12 barrier recorded while a render pass is open, or at the start of a list whose first draw continues the
previous list's pass, stays in that pass in three places:

| site | where | what it emits | when the pass ends instead (main) |
|---|---|---|---|
| `b` | `M4DX_OP_BARRIER` with the pass open | queue barrier + Fragment→Fragment encoder barrier (`Sync::in_pass`) | vertex-side waits on fragment work, `M4DX_BARRIERS=always` |
| `d` | the next draw after a UAV barrier held in the pass (`hold_uav`, `in_pass_due`) | same | same, plus draws whose vertex-side stages access UAVs |
| `c` | first draw of a list continuing the previous list's pass (`Carry`) | some draw of the pass may have written UAVs (`Pipeline::writes_uavs`): `Sync::in_pass` as above. Otherwise **queue barriers only** (`Sync::carry_in`) | vertex-side UAV writes in the pass, or `Sync::in_pass` refuses |

A queue barrier only orders the pass against earlier encoders, never against the pass's own earlier draws. The
encoder barrier is the only thing that orders those draws. The `c` path without UAV writes relies on "no draw
wrote UAVs, so nothing in the pass needs ordering". That misses a write after read: an earlier draw reads a UAV,
a later one overwrites it at another pixel.

## How often HZD hits it

`M4DX_PASSLOG` now logs `j <site> <writes> <any access> <geo access> <draws>` for every barrier kept in a pass
that orders render stages after render stages while a draw of the pass may access UAVs. It also logs
`Du <vs> <ps> <geo access> <geo writes> <writes>` for every draw that may access UAVs. M4DX_STATS counts
`inpass_uav`. `tools/replay/inpass_census.py LOG 5-59` summarises them.

| capture | in-pass barriers per frame (all `q`) | with UAV-accessing draws before it (`j`) | any UAV write in that pass, before or after |
|---|---|---|---|
| hzd4 | 10 (571 in frames 5–59) | **1** (55), all site `c`, writes 0 | **none** |
| hzd3 | 9 (495) | **1** (55), all site `c`, writes 0 | **none** |

- **The other ~9–10 per frame.** No draw of their pass accesses UAVs, so a queue barrier against earlier encoders
  is all they need. They are correct.
- **The one per frame.** It is the G-buffer: 1280×800, five colour targets (MTLPixelFormat 71/115/60/115/70) plus
  D32S8. HZD records it over many lists, with a NULL UAV barrier at a list start, and the pass is continued
  there (`c`, `Sync::carry_in`, 12–15 draws before it).
- **Shaders in that pass.** Its draws use 6 vertex shaders (042dc8bd17897537, 337815ae4d4235f2,
  8c2bc6a0d90d0e06, 2ae8ad47032fe411, f8465f747ec8bb2d, db826fd9a794a353). Each declares one UAV,
  `GlobalVertexCacheBuffer` (u0 space2, a typed `RWBuffer<uint>`-style buffer), and only reads it: `dxc -dumpbin`
  shows 15–33 `bufferLoad`, no store or atomic. M4DX's DXIL scan (`sig::writes_uavs`) agrees. The 16 pixel
  shaders of the pass declare no UAV and don't index the heap.
- **Verdict.** Every UAV access in the pass is a vertex-side read, so there is no cross-pixel hazard, and no
  same-pixel one either. The only UAV-writing draws in the frame are in passes that a barrier already ends,
  because their vertex shaders write UAVs (`Du 2e8d4601de80238c ... 1 1 1`, `r <n> barrier`).

## The D3D12 test: `inpasstest` (tests/sync/inpass.cpp)

- **Setup.** Full-screen draws into one R32_UINT 512×512 target with a UAV barrier between them, and a
  dependency through a root-UAV buffer, one uint per pixel. "Mirror" accesses go to the slot of pixel
  (W−1−x, W−1−y). Each scenario runs as 4 ExecuteCommandLists calls with new values.
- **Run.** Same test binary on a pure main build (000a3f5) and on the branch. 3 runs on main (12 iterations
  per scenario), 4+ runs with the flag.

| | scenario | M4DX path on main | main | `M4DX_INPASS_SPLIT=1` |
|---|---|---|---|---|
| A | write mirror → UAV barrier → read own | `d`: queue + encoder F→F | correct | correct (split) |
| B | write own → barrier → read own (control) | `d` | correct | correct (split) |
| C | read mirror → barrier → write own (RT masked) | `d` | correct | correct (split at the write) |
| D | A across a list boundary (one ECL) | `c` with writes: queue + encoder F→F | correct | correct (no carry) |
| E | C across a list boundary | `c` without writes: **queue barriers only** | **wrong, 12/12 iterations, 40–43 % of pixels** | correct (split at the write) |
| F | 16-draw chain in one list (syncbench `ip`'s pattern) | 15 × `d` | correct | correct |
| G | F with one list per draw | 15 × `c` with writes | correct | correct |

- **Native syncbench on the same machine.** `syncbench ip --rounds 1` still reports MISMATCH for every in-pass
  arm: classic memoryBarrier, MTL4 encoder F→F, V|F→V|F and All→All, and "M4DX in_pass". Through M4DX's
  encoding (MSC-converted shaders, root-UAV buffers, the same barrier calls), A, C, D, F and G came out right,
  also at 256² and 1024² (1024 tiles, more than the GPU has cores). Only the pass without an encoder barrier (E)
  failed.
- **Why they differ.** Not found. Candidates: the MSC-converted fragment shaders, or how their memory accesses
  are bound, may make the driver honour the barrier. So the M4DX in-pass encoder barrier is not shown unsafe on
  this machine, but the native bench says Metal doesn't promise it. Until that is understood, treat it as unsafe.
- **Default runs.** run-tests.sh runs `inpasstest` with ABCDFG by default (E fails without the flag) and the
  full set with `M4DX_INPASS_SPLIT=1`.

## The fix: `M4DX_INPASS_SPLIT=1` (opt-in; off = main's encoding)

- **A draw of the open pass may have written UAVs** (`Interp::pass_uav`). A barrier that orders render stages
  after render stages ends the pass (`Sync::in_pass` returns false, so the pending barrier goes to the next pass
  as usual). At a list start the pass isn't continued.
- **Draws of the pass only read UAVs** (`pass_uav_any` without writes). The barrier stays in the pass, as on main,
  and is remembered (`Interp::inpass_war`, carried with `Carry`). The first later draw of the same pass that may
  write UAVs ends the pass and re-arms the barrier, with the vertex stages if that draw writes from them, for
  the next pass. Passes that only read, like HZD's G-buffer, are never split.
- **Same-pixel cases.** They are split too: M4DX can't tell a typed `RWTexture` store at `SV_Position` from a
  scattered one without looking at the shader's addressing.
- **Counters and logs.** M4DX_STATS `inpass_uav` (kept barriers with UAV access before them) and `inpass_split`.
  Passlog `j`, `js <after> <before>` (a split at the barrier), `js w` (a split at a writing draw), `js c`, `Du`.

## Cost on HZD

- **Encoding.** hzd4 and hzd3 never take a split (`inpass_split` 0). With the flag, the passlogs (every event,
  as a multiset) are identical to flag off. Flag off matches main except the per-run variance in ECL-barrier
  lines and one list-start kind.
- **Images.** Image runs, never timed: on vs off worst 0.0017 % (hzd4) and 0.0085 % (hzd3) of pixels. Off vs off
  is also 0.0017 %, and main vs on 0.0032 %: replay noise.
- **Timing.** hzd4, `--no-images`, `M4DX_STATS=1 M4DX_STATS_GPUFREQ=1`, three arms rotated ABBA over 8 rounds.
  No vkd3d or other replay ran during any round. 7 rounds were clock-matched (MHz within 10 %); main's r7 ran
  at 1446 MHz and was dropped.

| arm | GPU busy ms/frame, median [range] | clock-matched median | vs main (clock-matched, per round) | MHz median | encoders, frames 5–59 | inpass_split |
|---|---|---|---|---|---|---|
| main 000a3f5 | 5.106 [5.080–5.450] | 5.104 | — | 1604 | 11266 | — |
| branch, flag off | 5.133 [5.096–5.534] | 5.125 | +0.66 % [−0.39..+6.15] | 1606 | 11266 | 0 |
| branch, `M4DX_INPASS_SPLIT=1` | 5.117 [5.068–5.326] | 5.118 | +0.40 % [−1.61..+0.69] | 1604.5 | 11266 | 0 |

- **Result.** Identical encoder, commit (1541) and barrier (28712) counts in every run. The differences are
  within the replay's noise.
- **Where a split costs.** Only where an app writes UAVs in a pass and orders them with an in-pass barrier.
  In syncbench `ip` (this machine, 1 round, 1620 MHz), 16 draws at 512² R32Uint took 72.1 µs in one pass and
  213.6 µs as one pass per draw with a queue barrier: about 9 µs per split, including the attachment store and
  reload.

## vkd3d-proton (full suite, `-j 6`, bottle m4dx-test-a1)

Flag off: 561 pass, the same as `m166-off` (561) apart from the known flakes: `device_factory_*` timed out,
`sdk_configuration_*` passed. Flag on: 563 pass, the same as `m166-off` apart from the `sdk_configuration_*`
flakes. No other test changed.

## Open

- Why M4DX's in-pass encoder barrier orders cross-pixel accesses in `inpasstest` but not in syncbench `ip`.
- An M2 Pro run of `inpasstest` (TBDR with fewer cores) and an HZD popcheck before any default-on decision.
  HZD has no split, so a popcheck should show nothing.
