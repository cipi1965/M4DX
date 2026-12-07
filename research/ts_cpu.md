<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Timestamp queries without `resolveCounterHeap`: `M4DX_TS_MODE=cpu` (2026-12-06)

**Since 2026-12-07 cpu mode is the default** (Matteo, after the A/Bs on the M5 Max, M4 and M2 Pro; NOTES.md).
`M4DX_TS_MODE=cb` restores #224's per-command-buffer GPU resolve and `=now` the resolve after each write. Where
this note says "default" for an arm or a run before that date, it means #224's mode, now `=cb`.

After #224 (one resolve per command buffer, READBACK `ResolveQueryData` deferred to the command buffer's end),
HZD still makes 9 `resolveCounterHeap` calls per frame, one per command buffer that holds a timestamp. Each call
idles the GPU for ~30–40 µs on the M5 Max and more on the M2 Pro/M4. With GPU timestamps disabled altogether
(the CPU-time diagnostic in research/xqueue_kick.md), GPU busy fell 8.2 % on hzd4, against −2.7 % for #224.
This note looks at ways to take the rest.

Every number here: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**.

## 1. Microbenchmark (bench/tscpubench.m)

One commit of K command buffers. Each runs a short compute dispatch (~50 µs) and then writes a
command-buffer-level timestamp, as `EndQuery(TIMESTAMP)` does. Medians of 40 reps, two runs that agree within 1 %:

| case (K = 16) | GPU µs per commit | vs no timestamps | per command buffer |
|---|---|---|---|
| none: no timestamp | 795 | | |
| cpu: timestamp only; `MTL4CounterHeap resolveCounterRange:` on the CPU after completion | 971–974 | +176 | **+11 µs** |
| gpu-cb: + #224's per-CB GPU resolve (fence encoder, `resolveCounterHeap`, blit copy) | 1483–1492 | +690 | **+43 µs** |
| gpu-once: timestamps in every CB, one GPU resolve of all K slots in the last CB | 1002–1008 | +210 | +13 µs |

K = 9 (HZD's count): none 463, cpu 536 (+8 µs/CB), gpu-cb 840 (+42 µs/CB), gpu-once 557 (+10 µs/CB).

- The resolve costs ~32 µs per call, as in #222. The timestamp write itself costs ~8–11 µs per command buffer here.
  That is the drain it implies ("after all earlier work"): the next command buffer's dispatch can't overlap the
  previous one any more. It is part of D3D12's meaning of a timestamp and stays in every option below.
- `resolveCounterRange:` costs **0.5–0.6 µs of CPU** for 9–16 values, and gives **exactly the same values** as the GPU
  resolve (0 mismatches in 160 checks). They are monotonic and none are zero.
- Batching all resolves into one call is almost as good as no resolve, but the one call still idles the GPU.

## 2. Options

| option | resolves/frame on hzd4 | GPU cost left | accuracy | verdict |
|---|---|---|---|---|
| (a) batch across command buffers up to the next observable point (queue Signal, Present) | ≥ 7 (one per direct-queue ExecuteCommandLists: HZD signals after each), by #224's census | ~0.22 ms/frame | exact | small gain, and the batch point must also come before any GPU reader of the query heap |
| (b) values from commit feedback `GPUStartTime`/`GPUEndTime`, written by the CPU | 0 | 0 | **per-commit granularity**: HZD's 14 stamps sit in 9 command buffers, so pairs around a pass inside one command buffer would read 0 or the whole command buffer, while the bench shows real stamps spread over the commit's whole window. Monotonic but useless for per-pass GPU timing | rejected |
| (c) a shader that reads the counter heap | — | — | — | not possible: `MTL4CounterHeap` is opaque, its only readers are `resolveCounterHeap` (GPU) and `resolveCounterRange:` (CPU) |
| (d) **CPU resolve**: `resolveCounterRange:` after completion, values written into READBACK memory before the app can see the fence | **0** | **0** | **exact** (same counter values) | **chosen** |

(d) is the CPU-timeline resolve Apple documents in MTL4Counters.h: "signaling an MTLSharedEvent after any workloads
write counters (and waiting on that signal on the CPU) is sufficient". It works because D3D12 lets only copies write
a READBACK heap and only the CPU read it, and every way the app can learn that the GPU is done goes through M4DX's
`FENCE_GET`/`FENCE_WAIT` calls.

## 3. Design (`src/unix/src/timestamps.rs`, `M4DX_TS_MODE=cpu`)

- `EndQuery(TIMESTAMP)` writes the command-buffer-level timestamp as before and records the query heap entry as
  **owed**: the counter-heap slot that holds its value and the command buffer (batch) that writes it. No resolve.
- `ResolveQueryData` into READBACK: entries that aren't owed are copied on the GPU as usual. The owed ones become a
  **CPU job** of the command buffer: once it has completed, the CPU reads the slots (`resolveCounterRange:`) and
  writes the values into the READBACK memory.
- Jobs run in the commit feedback handler, and **in `FENCE_GET` and `FENCE_WAIT` after the fence value is read**,
  before the call returns. Every `ID3D12Fence` path (GetCompletedValue, SetEventOnCompletion's event thread, the
  blocking waits) goes through these. A batch is done when its commit's feedback handler has run or the queue's
  timeline event has reached the commit's value. That value is signalled on the queue before any later app Signal, so a
  fence value the app sees reached implies the jobs before it are done, and they are written before the app sees it.
- Once a writer completes, its owed entries get their values on the CPU, so a ring slot is free after completion,
  as before.
- Any other reader of an owed entry (`ResolveQueryData` into DEFAULT, CUSTOM, upload or host memory, which the GPU may read)
  first **materializes** it into the query heap in its own command buffer: a staged CPU value if the writer has
  completed, otherwise the old GPU resolve of the slot. That is the only remaining `resolveCounterHeap`. HZD never
  takes it.
- Write order: a later GPU write (copy, texture→buffer copy, WriteBufferImmediate) into READBACK bytes that a job
  still has to write takes those bytes from the job (byte mask), so the later write wins as recorded. A later job
  takes the bytes from an earlier one.
- The owed map is looked up when a list is encoded, so its changes have to be applied in queue order. cpu mode needs
  the default `M4DX_ENCODE_ASYNC=queue` and no `M4DX_PARALLEL_ENCODE`; in any other configuration it falls back to
  #224's per-command-buffer mode and logs a line. Until 2026-12-07 it also needed `M4DX_QUEUE_THREADS=1` (section 5).
- Known limit: an entry stamped on one queue and resolved on another, where the reading list is encoded before the
  writing one (a GPU Wait on a fence signalled by work submitted later). The reader then sees the query heap's previous
  value. D3D12 allows this, but no known game does it. #224's mode has no such limit.
- `M4DX_TS_MODE=now` is an alias of `M4DX_TS_RESOLVE=now`. The default (unset) was #224 until 2026-12-07; it is
  now cpu mode, and `M4DX_TS_MODE=cb` gives #224. Without the queue threads, unset falls back to #224 silently.

## 4. Results (hzd4 replay, B2 flags `M4DX_UAV_TRACK=1 M4DX_LIST_CARRY=1 M4DX_PRODUCER_NARROW=1`)

Same binary, default (#224) vs `M4DX_TS_MODE=cpu`, `--no-images`, ABBA × 8 (16 runs each), median [range] of the
per-run medians:

| run | mode | GPU busy ms/frame | GPU span ms/frame | CPU ms/frame (mean) |
|---|---|---|---|---|
| main 4e258d9 merge, `--uav-barriers`, quiet machine | default | 5.004 [4.993–5.204] | 8.519 [8.119–8.613] | 8.530 |
| | cpu | **4.629** [4.606–4.956] (**−7.5 %**) | **8.154** [7.973–9.698] (−4.3 %) | 8.238 |
| 6fe774d (before the merge), no `--uav-barriers`, another agent's vkd3d running | default | 5.316 [5.258–5.590] | 9.157 [8.837–9.655] | 9.146 |
| | cpu | **4.947** [4.923–5.245] (**−6.9 %**) | 8.861 [8.570–11.453] (−3.2 %) | 8.919 |

The saving is 0.37 ms/frame, about 9 resolves × 40 µs. That is about what the "no GPU timestamps" upper bound gave
(−8.2 % in research/xqueue_kick.md, measured on another day).

`M4DX_STATS`: `ts_resolves` 9/frame → **0**; `ts_cpu_jobs` = `ts_deferred_copies` = 14/frame; `ts_materialized` 0.

Metal System Trace (one trace each; the machine was loaded, so the frame windows are long):

| per frame | default | cpu |
|---|---|---|
| unattributed n/a items | 8.85 | **0** |
| gaps "queued: unattributed kick (event/commit?)" | 7.5 (1.149 ms) | **0** |

Images vs default: worst 0.0023 % of pixels (the replay's usual noise), with and without `--uav-barriers`.

Accuracy: the values are the GPU's own counter values, read through the documented CPU path, and they are bit-identical
to the GPU resolve in the bench. timestamptest and tsordertest (which now also covers resolving in later lists, into
READBACK and into CUSTOM + GPU copy) pass in every mode. So do vkd3d's `test_query_timestamp`,
`test_query_timestamp_write_after_read`, `test_resolve_query_data_in_different_command_list`,
`test_resolve_query_data_in_reordered_command_list` and `test_resolve_non_issued_query_data`.

## 5. With `M4DX_QUEUE_THREADS` > 1 (2026-12-07)

Until now cpu mode fell back to #224's per-command-buffer GPU resolve with the default `M4DX_QUEUE_THREADS=2`, so
`M4DX_TS_MODE=cpu` alone did nothing (12 `resolveCounterHeap` calls per frame stayed). The reason: the owed map
(which query heap entries hold a timestamp only in the counter heap) is looked up when a list is encoded, and a
helper thread encodes later chunks of a call while the queue thread still encodes the earlier ones.

Design (`timestamps.rs`, `spec_*`): a helper never changes the shared state. It records what its chunk does in a
log of its own (`Op::Stamp`, `Op::Read` with the owed offsets it saw, `Op::Supersede` for GPU writes into buffers),
and looks owed entries up in the shared state plus its own earlier stamps. When the queue thread commits the chunk
(in queue order, before its command buffers), `spec_apply` first checks that each read sees the same owed offsets
now that the chunks before it are in. If they're the same, the log is applied: jobs, batches and supersedes come
out as with one encode thread. If not, the chunk is dropped and encoded again on the queue thread, the same way as a
mispredicted start state (`ts_spec_miss` counts these). A helper read that would have to materialize, or any
non-READBACK read of an owed entry, gives the chunk back the same way (DEFERRED). The rules of section 3 hold:
values are written before the fence the app can see; a later GPU write into the same READBACK bytes wins; the
cross-queue limit is unchanged. With `M4DX_TS_MODE=cb` (unset before 2026-12-07) nothing changes (`spec_begin`
does nothing).

Tests: tsordertest gained cases H-K (20 calls of seven lists: a resolve in the list after the stamp, copy-then-resolve
and resolve-then-copy into the same READBACK bytes, an entry stamped again and resolved into READBACK and CUSTOM +
GPU copy). They pass with `M4DX_QUEUE_THREADS` 1/2/4 × `M4DX_TS_MODE` default/cpu/now × `M4DX_QUEUE_PAR_CHUNKS` 2/64.
With QT=2 + cpu the test does hit `ts_spec_miss` (12–15 per run) and still passes. tools/run-tests.sh passes with
`M4DX_TS_MODE=cpu`. Full Mac vkd3d with `M4DX_TS_MODE=cpu`: 563/599 against 561 for m166-off, and the only
differences are the known flakes (sdk_configuration ×2 pass, root_signature_embedded crash → timeout).
During live HZD runs on the same Mac, timestamptest, readbacktest and fenceevents fail on main too (GPU waits not
honoured, no Metal error reported). Those runs were discarded.

Results, hzd4 replay `--uav-barriers --no-images`, `M4DX_STATS=1 M4DX_STATS_GPUFREQ=1`, rounds D T O O T D, 8 rounds
(16 runs per arm), one binary. D = defaults (QT=2), T = QT=2 + `M4DX_TS_MODE=cpu`, O = QT=1 + `M4DX_TS_MODE=cpu`.
"Encode CPU" = `submit_thread_cpu` + `queue_par_cpu` per frame (frames 5–59). Ratios are per round vs D (median
[min–max]); rounds whose GPU clock differed by > 10 % between arms are dropped. **M5 Max 40-core GPU, macOS 27.2.1,
CrossOver 26.3.**

| flags | arm | GPU busy ms | vs D | MHz | ts_resolves / frame | CPU jobs / frame | queue thread CPU ms | helper CPU ms | encode CPU vs D |
|---|---|---|---|---|---|---|---|---|---|
| `M4DX_RR_NARROW=1` (quiet) | D | 4.834 [4.816–4.909] | | 1603 | 12 | 0 | 2.98 | 1.06 | |
| | T | **4.351** [4.325–4.381] | **−10.1 %** [−10.9..−9.4] (8/8) | 1599 | **0** | 14 | 2.83 | 1.00 | −3.4 % |
| | O | 4.351 [4.324–4.384] | −10.1 % [−10.8..−9.7] (8/8) | 1601 | 0 | 14 | 2.88 | 0 | −29.6 % |
| none (other agents' vkd3d running) | D | 5.159 [5.071–6.687] | | 1603 | 11 | 0 | 2.11 | 1.16 | |
| | T | **4.695** [4.627–6.730] | **−8.3 %** [−15.8..−1.8] (6/8) | 1589 | **0** | 14 | 2.31 | 1.29 | +1.0 % |
| | O | 4.696 [4.623–5.993] | −9.0 % [−15.1..+3.6] (8/8) | 1599 | 0 | 14 | 3.13 | 0 | −7.8 % |

So with QT=2, cpu mode now gives the whole GPU saving that QT=1 gave, and hzd4 had no spec misses at all (every
helper chunk's log applied). Images (hzd4, one image run per arm vs main 32ab3d4): every arm passes compare.py at the
default tolerance. At tolerance 0 the same four frames (26, 27, 35, 36; ~1.5 % of pixels) differ in every arm,
defaults included: that is the replay's usual nondeterminism (research/replay.md).

Side finding: on hzd4 the QT=2 helpers don't shorten the queue thread (2.83–2.98 ms with helpers, 2.88 ms without
them in the quiet batch), so QT=1 spends ~1 ms/frame less total CPU for the same GPU time. Whether that holds on the
CPU-bound M2 Pro needs a live A/B there.
