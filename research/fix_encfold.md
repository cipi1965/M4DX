<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Fewer MTL4 compute-encoder boundaries: `M4DX_ENC_FOLD=1` (fix topic `encfold`, 2026-12-07)

**Question.** research/m3vm4_sync.md found that each Metal 4 compute-encoder boundary costs 10–20 µs of GPU time on
the M2 Pro (Apple8) and 3–7 µs on the M5 Max, while classic Metal merges back-to-back compute encoders for free.
Where does M4DX open a compute encoder of its own next to another one, and what does folding them save?

**Answer.** On the hzd4 replay M4DX opens **52.5 compute encoders per frame**. `M4DX_ENC_FOLD=1` takes that to
**38.9 (−13.6, −26 %)**. That makes the frame **3.7 % cheaper on the M2 Pro** (13.77 → 13.31 ms GPU busy,
19.10 → 18.45 Mcycles/frame; all 11 rounds better than both main and flag-off). On the M5 Max the gain is
**−2.5 %** in the 5 rounds whose clocks matched. Images are unchanged (within replay noise on hzd3 and hzd4).
The flag is off by default. With it off, the Metal command stream is the same as main's.

Machines:
- **M2 Pro 16-core GPU (Apple8), 32 GB, macOS 27.0.1**: replay x86_64 under Rosetta, MSC 4.0b3 via `M4DX_MSC_PATH`.
- **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**.

Both run the same binaries, built on the M5 Max from main 98dcb4b plus this branch. Capture hzd4,
`m4dx-replay hzd4 out --no-images --uav-barriers`, `M4DX_STATS=1 M4DX_STATS_GPUFREQ=1`.

## Where the compute encoders come from

`M4DX_STATS` now prints `cenc prev>src=n`: every compute encoder opened, by the site that opened it (`src`) and by
what the previous encoder in the same command buffer was (`prev`: another compute site, `R` for a render encoder, `-`
for none). It also prints `cfold src=n` for work that went into the open encoder instead.

The table covers hzd4 on the M5 Max, per frame over frames 5–59 of the stats window. The M2 Pro counts are within
±1 of these; its replay idles the queue less often, so it gets 8.4 ECL barriers per frame instead of 7.5.

| source (site in queue.rs) | main | `M4DX_ENC_FOLD=1` |
|---|---|---|
| dispatch after a render pass (`R>dispatch`) | 13.0 | 13.0 |
| dispatch as the first encoder of a command buffer (chunked commits, idle-queue calls) | 6.7 | 6.5 |
| dispatch after another compute encoder (ECL 2.1, UAV clear 2.0, texture copy 1.0, dispatch 1.25) | 6.3 | 3.3 |
| ExecuteCommandLists barrier (`encode_ecl_barrier`, empty) | 7.5 | 7.7, of which **2.8 now hold the list's first work** |
| buffer copies (`copy_encoder`) | 7.0 | 8.5, now including texture copies and UAV clears that open the encoder |
| `CopyTextureRegion` texture→texture (one encoder per copy) | 10.0 (6.0 of them right after another texture copy) | 0, folded (`cfold copy_tex` 7.0) |
| `ClearUnorderedAccessView` | 2.0 | 0, folded into `copy_encoder` |
| tail barrier, query/SO helpers, `qops`, write-immediate, predication | 0 | 0 |
| **total** | **52.5** | **38.9** |

What still ends a compute encoder (passlog, flag on, per frame): end of list 16.0, SetRenderTargets 6.1, a draw
6.9, and a **timestamp query 10.2**. Of those queries, 5.2 per frame end an empty ECL encoder.

- **HZD starts many lists with a timestamp query.** `writeTimestampIntoHeap` is a command-buffer command between
  encoders, so the ECL encoder has to end before it. The list's first dispatch then needs an encoder of its own.
- That is where most of the 5.5 compute→compute boundaries per frame that remain come from: 3.9 are ECL encoders
  followed by a timestamp and then compute work.
- Moving the timestamp in front of the ECL barrier would change what it measures (it would no longer wait for the
  previous ExecuteCommandLists call), so it was left alone.
- The tail-barrier encoder (`encode_tail_barrier`) never appears. In queue mode the next list adopts the pending
  barrier (`SyncTail`). Neither do the helper passes (query resolves, SO, write-immediate), which HZD doesn't use in
  this capture.

## What the flag changes

1. **The ExecuteCommandLists barrier stays open** (`ecl_open`). It used to be an empty compute encoder with a
   consumer barrier (All → Dispatch|Blit) at its start and a producer barrier (Dispatch|Blit → All) at its end.
   Now the encoder is opened with the same consumer barrier, and the call's first list adopts it as its open
   compute encoder (`Interp::cenc`), with `Sync::producer |= All`.
   - If the list's first encoder work is a dispatch, copy or UAV clear, it continues that encoder (`app_continue` /
     `copy_encoder`).
   - Anything else (render pass, timestamp, helper pass) ends it first. That gives exactly the old empty encoder.
   - Either way it ends with the producer barrier to All, so everything after it waits for everything before the
     call, as before.
   - The only ordering change is in the stricter direction: later work now also waits for the list's first
     dispatches.
2. **Texture copies continue the open compute encoder.** Plain `CopyTextureRegion` copies used to `end_encoder()`
   and open their own encoder. Now they end only an open render pass and go through `copy_encoder`, as buffer copies
   already do:
   - an encoder barrier Dispatch|Blit → Dispatch|Blit for the work earlier in the encoder;
   - the full queue barrier All → All for earlier encoders (`transfer_continue`);
   - `pending_all` for what follows.

   The staged depth↔colour and BC↔uncompressed copies keep their own encoders.
3. **`ClearUnorderedAccessView` continues the open compute encoder** (`transfer_encoder`) the same way, instead of
   `end_encoder()` plus an encoder of its own.

**What stays a boundary:**
- render passes;
- timestamps (`writeTimestampIntoHeap`, and the TS resolve encoders with their MTL4 fences);
- queue signals and waits, which are command-buffer and queue level;
- SetPredication and the emulated ExecuteIndirect (GPU round trips);
- query and SO helper passes.

**What else is the same:**
- Residency is per queue and command buffer, not per encoder.
- Encoder counting for the chunked commits (`M4DX_QUEUE_CHUNK`) counts a folded encoder as it would have counted
  the separate one (`fold_noted`), so command buffers are cut at the same places: 1541 commits per replay in all
  three arms.
- Only with the default barrier mode (`M4DX_BARRIERS` unset).

## Timing

### M2 Pro

11 rounds, arms interleaved main/off/on then on/off/main, one round per `gpu.lock` hold, all on AC. GPU busy is
the mean over frames 5–59 of frames.csv. MHz comes from the stats window over the same frames. Mcycles = busy ms ×
MHz / 1000. No round was dropped: every clock was within 1 % of 1386 MHz.

M2 Pro 16-core GPU (Apple8), 32 GB, macOS 27.0.1, replay x86_64 under Rosetta, MSC 4.0b3, hzd4

| arm | GPU busy ms/frame (median) | MHz | Mcycles/frame | vs main, paired median [IQR] |
|---|---|---|---|---|
| main 98dcb4b | 13.768 | 1386 | 19.10 | — |
| branch, flag off | 13.796 | 1386 | 19.13 | +0.17 % [−0.91, +0.74] |
| branch, `M4DX_ENC_FOLD=1` | **13.309** | 1386 | **18.45** | **−3.74 % [−4.38, −3.19]** |

- The saving is about 0.46 ms per frame for about 13.6 fewer encoders, roughly 34 µs per folded encoder.
- That is above m3vm4_sync.md's 10–20 µs per boundary. Most folds remove a boundary whose new encoder began with a
  full All → All queue barrier (texture copies, UAV clears), and the ECL fold also removes an empty encoder's
  producer → consumer hop.

### M5 Max

10 rounds with no vkd3d run active, same arms and order. Rounds whose clocks differed by more than 10 % between arms
were dropped (5 of 10: the replay's clock wanders between 1190 and 1620 MHz on this machine).

M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3, hzd4

| arm | GPU busy ms/frame | MHz | Mcycles/frame | vs main, paired median [IQR] |
|---|---|---|---|---|
| main 98dcb4b | 4.984 | 1609 | 7.96 | — |
| branch, flag off | 5.050 | 1614 | 7.84 | −0.95 % [−1.46, +0.91] |
| branch, `M4DX_ENC_FOLD=1` | **4.859** | 1609 | **7.82** | **−2.51 % [−4.16, −1.31]** busy, −2.38 % Mcycles |

An earlier 8-round series ran while another agent's vkd3d run was active. Its clocks were spread over 980–1620 MHz,
and only 2 rounds survived the filter (on −3.4 % busy, +0.3 % Mcycles). It is not used.

## Correctness

- **Images:** one image run each of main, flag off and flag on, on hzd3 and on hzd4 (`compare.py`).
  - hzd4: worst frame 0.0030 % of pixels changed for both on and off against main.
  - hzd3: worst frame 0.0065 % for on and 0.0075 % for off against main.
  - These are replay noise: the off arm encodes exactly like main.
- **Logs:** no "fence value never reached", GPU errors or validation messages in any run.
- **Layer tests** (`tools/run-tests.sh`, bottle m4dx-test-a2): 49/49 pass with the flag off and with it on.
- **vkd3d-proton**, full Mac suite (`tools/run-vkd3d.py -j 6`), against pm/m166-off.csv (561 raw):
  - flag off: 563/599;
  - flag on: 561/599.
  - Every difference is one of the known flakes:
    - on: `test_device_factory` and `test_sdk_configuration1` time out;
    - off and on: the `test_sdk_configuration_*` timeouts of the baseline pass.
- **After rebasing on 50dd502 (#267, `M4DX_TEX_USAGE_NARROW`):**
  - The texture-copy and UAV-clear paths #267 added stage through a buffer, and end the open compute encoder
    first.
  - run-tests: 49/49 with the flag off and with it on.
  - vkd3d with the flag on: 563/599. It differs from the baseline only in the two `test_sdk_configuration_*`
    timeouts, which now pass.
  - hzd4 images: flag on vs flag off, worst frame 0.0059 %. A second pair of runs gave on vs on 0.0122 % and off vs
    off 0.0027 %, so that is replay noise.

## Reproduce

```sh
M4DX_STATS=1 M4DX_ENC_FOLD=1 m4dx-replay hzd4 out --no-images --uav-barriers   # last stats line: cenc / cfold
M4DX_ENC_FOLD=1 M4DX_PASSLOG=pl m4dx-replay hzd4 out --no-images --uav-barriers  # 'c <cmds> <reason>' = compute ends
```
