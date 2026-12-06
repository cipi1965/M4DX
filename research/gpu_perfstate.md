<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# GPU performance state (DVFS clocks) and M4DX's submission pattern

Question: the M4 Mac mini fell into a "slow state" in 3 of 8 M4DX HZD runs: GPU ms about 2x for the whole load.
None of 3 D3DMetal runs did. M4DX also idles the GPU more per frame (~4.5–5 ms vs ~1.5 ms, in many short gaps).
Does our submission pattern make the GPU clock down, and is there a pattern or hint that keeps it up?

Machine for every number here: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3** (main f6372c6 / 192c7d4,
branch `gpu-perfstate`). Other agents shared the machine. Runs marked "contaminated" had a vkd3d-proton run by
another agent going at the same time.

## Summary

- **You can read the GPU clock without sudo, Xcode or Instruments.** IOReport's "GPU Stats" group has the
  P-state residency (`GPUPH`) and the power-controller mode (`PWRCTRL`). The clock of each P-state is in the
  `pmgr` IORegistry node. Three tools here read it:
  - `bench/gpufreq.c`: a CLI that prints the clock over time.
  - `M4DX_STATS_GPUFREQ=1`: adds the clock to the `m4dx stats:` line.
  - `bench/clockbench.m`: a synthetic benchmark.

  This is how the M4 Mac mini can tell a clock drop from a real cost change (recipe at the end).
- **Instruments' "GPU Performance State" track is coarse:**
  - It has only three levels: Minimum, Medium and Maximum.
  - It reports a state only while the GPU is active.
  - Every row has `is-induced = Yes`, with the narrative "… due to active device conditions", even when nothing
    was induced.

  `metal_trace.py perfstate` now extracts the track over time, next to busy fraction and idle gaps. For actual
  clocks, use IOReport.
- **On the M5 Max the clock follows slack, not gap shape.**
  - When the GPU has slack, the controller lowers the clock until the work fills about 50–70 % of the frame. That
    happens when frames are paced by V-sync or the CPU, with 4–8 ms of GPU work per 16.7 ms. The clock goes down
    to 650–1300 MHz from 1620 MHz, and the same work takes 1.2–2.5x longer in GPU ms.
  - With little slack (12 ms of work per 16.7 ms), or when the CPU waits on the GPU (unpaced), it stays at or
    near 1620 MHz. This holds even with 27 short CPU-visible gaps per frame and 30–40 % idle.
  - Splitting the same work into 1, 14, 27 or 54 command buffers, with or without per-CB CPU gaps, or merging the
    idle into 2 long gaps, changed the clock **less than run-to-run noise does**. The same pattern gave 658 vs
    841 MHz, or 1017 vs 1297 MHz, in back-to-back repeats.
- **No submission pattern measurably avoided low clocks, so no pattern flag is proposed.**
  - The one lead was that a CPU blocked in `waitUntilSignaledValue`/`waitUntilCompleted` got PRFBOOST and the top
    clock, while listener notifications (M4DX's fence-event thread, #197) and polling didn't. It did not
    reproduce in a clean repeat. A prototype `M4DX_FENCE_BLOCKING_WAIT` was written and dropped.
- **Other GPU clients change the controller mode.**
  - With another agent's vkd3d run active, the controller often switched to `PWR_ZONE` (a power-limit zone). It
    then held 900–1500 MHz even for GPU-bound work.
  - An M4 Mac mini run with something else on the GPU, or that is power or thermal limited, would look like the
    slow state.
- **This matters for every replay A/B.**
  - The replayer runs frames one at a time and waits for the CPU, so the GPU is only ~45 % busy.
  - In one replay the clock decayed from 1620 to ~1000 MHz within 0.4 s. In another it stayed at 1620 MHz the
    whole time.
  - Image runs ran at ~950 MHz vs ~1600 MHz for `--no-images`. That explains replay.md's "image runs ~30 %
    slower" and the +37.6 % "regression" compare.py reported between two image runs of identical GPU code (below).
- **Most likely reading of the M4 slow state**, to be confirmed with the recipe:
  - The slow-state runs had GPU slack: CPU-bound or V-synced frames. DVFS lowered the clock, and GPU ms doubled
    without being the bottleneck.
  - Or they ran while the GPU was power-zoned or thermally limited.

  Either way, GPU ms alone can't rank builds on the M4. Record the clock next to it.

## What Apple documents (and what it doesn't)

[DOC] = Apple documentation, WWDC or Apple staff; [3P] = third party; [NF] = searched, not found.

- [DOC] "The GPU performance state … is managed by the operating system, which will lower or raise the state
  depending on device thermals, system settings, GPU utilization, and other parameters." Instruments' Metal System
  Trace has "a track for GPU performance state" (Xcode 13+). The state can be pinned for a trace from the
  recording options, or with Xcode → Devices and Simulators → Device Conditions → GPU Performance State, "as long
  as it can sustain it". WWDC21 10157, <https://developer.apple.com/videos/play/wwdc2021/10157/>.
- [DOC] The Metal debugger profiles at the captured state by default; the GPU Profiler lets you pick one.
  <https://developer.apple.com/documentation/xcode/optimizing-gpu-performance>
- [DOC] An app can't read the device condition ("reading the GPU Performance state condition is not supported").
  <https://developer.apple.com/forums/thread/734696>
- [DOC] The Metal Performance HUD has no frequency or performance-state metric. It has GPU time, frame interval,
  present delay, thermal state, refresh rate and Game Mode.
  <https://developer.apple.com/documentation/xcode/understanding-metal-performance-hud-metrics>
- [DOC] **No API to request higher clocks.** An Apple engineer wrote "There is currently no way to hint the GPU to
  ramp up before executing work." <https://developer.apple.com/forums/thread/702651>.
  - In <https://developer.apple.com/forums/thread/768160>, a developer found that bursty CPU↔GPU ping-pong never
    raised the state, and forcing Maximum in Instruments made the app about 2x faster.
  - DTS called the spin-the-GPU workaround "wasteful and not future-proof"; the issue is "under investigation"
    (May 2025).
  - The developer's write-up: [3P] <https://anukari.com/blog/devlog/waste-makes-haste>. A deeper queue blocked on
    shared events didn't help; one continuously spinning warp did.
- [NF] Metal 4 (`MTL4CommandQueue`, its descriptor) has no sustained-performance or performance-state hint.
  - The only queue "hint" concerns counter timestamp accuracy.
    <https://developer.apple.com/documentation/metal/gpu-devices-and-work-submission>
  - iOS 26 has a "Sustained Execution Mode" for games, but it caps performance at the steady state. It is not a
    boost, and has no macOS equivalent. WWDC25 209, <https://developer.apple.com/videos/play/wwdc2025/209>.
- [DOC] Game Mode gives the game "highest priority access to your CPU and GPU, lowering usage for background
  tasks". It needs full screen and `LSSupportsGameMode` (`GCSupportsGameMode` before that), and the app can't
  trigger it.
  - <https://support.apple.com/HT213658>, <https://developer.apple.com/forums/thread/782343>
  - [NF] No statement that Game Mode raises GPU clocks.
- [DOC] Thermals and Low Power Mode: read `ProcessInfo.thermalState` and the power-state notification, and target
  a sustainable frame rate (WWDC18 612). macOS 26 Low Power Mode is "tuned for gaming" (WWDC25 209).
- [NF] No Apple statement links DVFS to:
  - `displaySyncEnabled`, `maximumDrawableCount`, ProMotion/VRR or presentation mode;
  - App Nap or `beginActivity`;
  - the submitting thread's QoS or `MTLCommandQueue` options.

  They can only matter through the GPU's idle fraction (inferred). The data below agrees: slack is what counts.
- [3P] Sudoless readers of the IOReport counters:
  - macmon: <https://raw.githubusercontent.com/vladkens/macmon/main/readme.md>. On macOS 27 its energy counters may
    stop; the residency counters still work here.
  - agtop and socpowerbud.
  - `powermetrics --samplers gpu_power` prints the same data but needs root.
- [3P] Asahi: GPU DVFS runs in the GPU coprocessor's firmware; the init data carries the DVFS state table.
  <https://asahilinux.org/docs/hw/soc/agx/>

## Observing the clock

### IOReport (no sudo, no Xcode): `bench/gpufreq.h`

- `IOReportCopyChannelsInGroup("GPU Stats", "GPU Performance States")` → channel `GPUPH`.
  - It holds residency in `OFF, P1..P15`, in 24 MHz ticks.
  - P-state *i* runs at entry *i* of the `pmgr` node's `voltage-states9` property: (frequency, voltage) pairs,
    entry 0 = 0 Hz.
  - On the M5 Max the steps are 338 486 636 796 888 988 1084 1182 1278 1374 1470 1578 1620 MHz. The values are
    in Hz; some chips store kHz, and the code handles both.
- `"GPU Power Controller States"` → `PWRCTRL`: which controller set the state. The names seen here:

  | name | when it appeared |
  |---|---|
  | `PERF` | normal utilisation control |
  | `PRFBOOST` | boost, after idle → busy and with a CPU waiting on the GPU |
  | `DEADLINE` | seen with CPU-waited GPU-bound chains |
  | `PWR_ZONE` | power-limit zone, seen when another process loaded the GPU |
  | `CORE_EFF` | |
  | `CLTMLIMI` | thermal |

  Other channels in the group: `GPU_CLTM` (thermal-induced states), `PZRSDNCY` (power-zone residency) and
  `AFRSTATE`.
- libIOReport is a private system library. M4DX itself only `dlopen`s it when `M4DX_STATS_GPUFREQ` is set; the
  bench tools link it. It works under Rosetta, which matters because the unix side is x86_64.
- `active` is "not OFF" (power-gated). That is not GPU busy: a 45 %-busy replay shows ~95 % active.

`bench/gpufreq --ms 100` prints one line per interval: `t active MHz at_max% <MHz:share> | ctrl <modes>`. Example
from the start of a replay's frame window, hzd3, flags run. The clock decays while the GPU stays ~45 % busy:

```
    3.54  94.5%   1604 MHz  98.8%  1620:99% 338:1% | ctrl PERF:100%
    3.81  98.6%   1591 MHz  53.8%  1620:54% 1578:43% 1470:3% | ctrl PERF:100%
    3.87  95.3%   1475 MHz   0.0%  1578:28% 1470:54% 1374:17% | ctrl PERF:100%
    3.92  93.3%   1292 MHz   0.0%  1470:5% 1374:35% 1278:42% 1182:17% 338:1% | ctrl PERF:100%
    3.97  96.1%   1129 MHz   0.0%  1278:1% 1182:52% 1084:43% 988:3% | ctrl PERF:100%
    4.03  96.1%   1016 MHz   0.0%  1084:35% 988:63% 888:2% | ctrl PERF:100%
```

### Instruments: `metal_trace.py perfstate`

- `gpu-performance-state-intervals` has rows only while the GPU is active, and only 3 levels.
- Every row on this Mac says `is-induced = Yes`, "… GPU Performance state due to active device conditions",
  whatever the level. Don't read "induced" as "pinned".
- `perfstate` prints three things:
  - time per state with busy % and gaps/ms;
  - the segments in order;
  - a timeline per `--bucket-ms`, plus each drop to a lower state (segments ≥ 5 ms) with the busy % and gap
    pattern of the bucket before it.
- `--window` restricts it to the frames.
- The 3-level label and the IOReport clock don't map 1:1: hzd3-def2 was "Maximum 99 %" and 1610 MHz, while
  hzd3-def was "Medium 58 %" and 1200–1600 MHz. Use IOReport for clocks.

## Measurements

### Synthetic: `bench/clockbench.m`

The same GPU work per frame (an ALU-bound kernel in ~100–360 µs units) is submitted with different command-buffer
counts, gap patterns, CPU wait mechanisms and pacing. Each pattern runs 2 s to settle and is then measured for
4–6 s; the GPU sits idle for 2 s before each pattern. The clock is the IOReport residency-weighted MHz while not
OFF. Metal 3 queue.

**Paced at 60 Hz (`p60`), 8 ms of work per 16.7 ms frame.** Two passes, about 5 min apart; pass 2 ran the
patterns in ABBA order.

| pattern | pass 1 MHz | pass 2 MHz (A, B) | notes |
|---|---|---|---|
| p60-1q: 1 CB per frame | 1023 | 658, 841 | |
| p60-14q: 14 CBs queued | 1173 | 1150, 1366 | pass 2 partly PWR_ZONE |
| p60-27q: 27 CBs queued | 1400 | 1190, 1276 | pass 2 PWR_ZONE |
| p60-14g: 14 CBs, CPU waits each | 1257 | | |
| p60-27g: 27 CBs, CPU waits each | 1189 | 1297, 1017 | |
| p60-27L: 2 long gaps, same idle as 27g | 1232 | | |

- With 4 ms of work per frame the clock was 629–1591 MHz, with no consistent order between patterns.
- With 12 ms of work per frame it was 1550–1604 MHz in the uncontended half and 1122–1451 MHz once PWR_ZONE set
  in (contaminated).

Within a pass the CB count seemed to matter: 27q above 1q in both passes. The spread between repeats of one
pattern is as large as that difference, though (1q: 658 vs 841; 27g: 1297 vs 1017).

**Unpaced (`free`, the next frame starts when the last completes), 8 ms of work, 27 CBs, CPU waits after each:**

| wait mechanism | hold 3 (vkd3d starting) | hold 4 pass A (clean) | hold 4 pass B |
|---|---|---|---|
| g: `-waitUntilCompleted` | 1620 (PRFBOOST 77 %) | 1454 (DEADLINE 38 %) | 1559 |
| e: `-waitUntilSignaledValue:` | 1620 (PRFBOOST 70 %) | 1620 | 1146 (PWR_ZONE 86 %) |
| n: `notifyListener` + semaphore (M4DX's fence-event thread) | 1186 | 1620 | 1413 (PRFBOOST 54 %) |
| p: poll `signaledValue` | 1309 | 1619 | 1349 |

Hold 3 suggested that blocking waits boost and listener/poll waits don't. In hold 4's clean pass every mechanism
reached 1620 MHz, so the hypothesis is not supported.

When the GPU is the bottleneck, it runs at or near the top clock in every pattern, despite 30–40 % idle in 27
short gaps (gpu_busy 60–70 %). Lower clocks then come from contention (PWR_ZONE), not from the gap pattern.

### HZD replay (hzd3, hzd4), defaults vs `M4DX_UAV_TRACK=1 M4DX_LIST_CARRY=1 M4DX_PRODUCER_NARROW=1 M4DX_QUEUE_THREADS=2` (the defaults since #232; these runs used main 192c7d4, before it)

- Setup: Metal System Trace (deferred), with `bench/gpufreq --ms 50` alongside, 2 runs per config per capture,
  main 192c7d4.
- `metal_trace.py perfstate --window <frames> --frames 60`, share of the Instruments state over the 60-frame
  window:

| run | Minimum | Medium | Maximum | busy | gaps/ms | frames.csv GPU busy median |
|---|---|---|---|---|---|---|
| hzd3 defaults #1 | 8 % | 58 % | 34 % | 45.9 % | 3.31 | 7.04 ms |
| hzd3 defaults #2 | 1 % | 0 % | 99 % | 42.8 % | 3.39 | 7.36 ms |
| hzd3 flags #1 | 15 % | 41 % | 44 % | 48.2 % | 3.48 | 7.32 ms |
| hzd3 flags #2 | 0 % | 0 % | 100 % | 43.3 % | 3.79 | 7.39 ms |
| hzd4 defaults #1 | 14 % | 18 % | 68 % | 40.3 % | 3.11 | 7.17 ms |
| hzd4 defaults #2 | 9 % | 50 % | 41 % | 48.7 % | 3.43 | 7.21 ms |
| hzd4 flags #1 | 33 % | 27 % | 40 % | 48.9 % | 3.42 | 7.35 ms |
| hzd4 flags #2 | 15 % | 26 % | 59 % | 47.1 % | 3.48 | 7.17 ms |

- Repeats of one configuration differ more than the two configurations do (hzd3 defaults: 34 % vs 99 % Maximum).
  The flag set doesn't change the perf-state picture measurably on the replay.
- The replay is a poor model of the live pacing: frames don't overlap and the CPU encodes in between, so the GPU
  sits at ~45 % busy, inside the band where the controller lowers clocks.
- Drops to a lower state came after 100 ms buckets with 40–53 % busy and 300+ gaps (median 17–27 µs). The same
  pattern held the Maximum state elsewhere in the run, so the gaps don't trigger the drops.
- Image runs: the stats build's image run averaged 950 MHz (`gpu_clock`), against 1603 MHz in a `--no-images` run.
  compare.py then reported a +37.6 % GPU regression between two image runs of identical GPU code (main vs this
  branch). That is DVFS, not code; gate timing on `--no-images` and record the clock.

### Validation of this branch (flag off), and how noisy replay timing gets under contention

- Setup: hzd3 `--no-images`, ABBA, 8 rounds, main f6372c6 (A) vs this branch (B), with `bench/gpufreq` alongside.
  4 vkd3d processes from other agents were running at the start and 11 at the end.
- GPU busy over frames 1–59:
  - A: median 585.6 ms (509.7–987.7).
  - B: median 637.2 ms (472.9–969.1).
  - Median clock over each run: 852 vs 948 MHz, per-run range 489–1187 MHz.
- A clean run of this capture is ~380 ms, so these runs were contended and DVFS-bound. The +8.8 % between the
  medians is noise: with `M4DX_STATS` unset the branch doesn't run any new code.
- Images were identical within the usual nondeterminism (worst 0.0025 % of pixels).
- `run-tests.sh`: 31/31 PASS.
- vkd3d-proton: 561/599, the same as the m166-off baseline. Only the known flaky
  `test_sdk_configuration*`/`test_device_factory_creation`/`test_root_signature_embedded` timeouts moved.
- With `M4DX_STATS=1 M4DX_STATS_GPUFREQ=1` the window line read `gpu busy_ms=568.9 | gpu_clock mhz=860 active=79%
  at_max=6% ctrl=PERF:96%,PWR_ZONE:4%`. That is the information a GPU-time comparison needs next to it.

## Why no flag

The brief asked for a flag if a submission pattern measurably avoided low clocks. None did on the M5 Max:

- The clock follows slack, which M4DX can't remove without doing more work: the frame's GPU time is what it is.
- CB count, gap shape and wait mechanism stayed within run-to-run noise.

Rejected options:

- **Keeping the GPU busy** with filler work or a spinning warp. This is the only proven "boost", and Apple calls
  it wasteful. It costs power and doesn't speed up a CPU-bound frame.
- **A blocking-wait hint** (`M4DX_FENCE_BLOCKING_WAIT`: a unix thread blocked in `-waitUntilSignaledValue:` for
  each SetEventOnCompletion value). Prototyped, then dropped when the clean repeat removed the evidence.

The PR instead adds what the M4 Mac mini needs to find out what its slow state is: `M4DX_STATS_GPUFREQ`.

## Recipe for the M4 Mac mini (no Xcode / Instruments)

It needs only the Command Line Tools (already there to build M4DX) and a build with `M4DX_STATS_GPUFREQ`.

1. **Detect the slow state.** Run HZD as usual with `M4DX_STATS=1 M4DX_STATS_GPUFREQ=1`.
   - Every 2 s the log line gets `| gpu busy_ms=… ms_per_frame=… | gpu_clock mhz=… active=…% at_max=…% ctrl=…`.
   - The M4's top clock is in the gpufreq banner (step 2), or in `ioreg -l -n pmgr | grep voltage-states9`.
   - Slow state = `ms_per_frame` ~2x the usual for the scene **and** `mhz` well below the top step. Check the
     present rate from the Metal HUD or stats `present n=` too.
   - Read `ctrl`:
     - `PERF` only: utilisation control, meaning the GPU had slack.
     - `PWR_ZONE` or `CLTMLIMI`: power or thermal limiting. Check what else is running, and `pmset -g therm`.
2. **Optional, independent of M4DX:** build and run the sampler next to the game:

   ```sh
   clang -O2 bench/gpufreq.c -o /tmp/gpufreq -lIOReport -framework IOKit -framework CoreFoundation
   /tmp/gpufreq --ms 500 > gpufreq.log      # Ctrl-C at the end prints the run total
   ```

   This also works for D3DMetal runs, which don't have M4DX_STATS. Compare D3DMetal's clock with M4DX's in the
   same scene.
3. **Interpret.** If slow-state runs show low `mhz` with `PERF`, and the present rate is unchanged (V-sync or
   CPU-bound), the GPU simply had slack. The doubled GPU ms is the controller saving power, not lost frames.
   - If the present rate *drops* with low `mhz` and `PERF` only, the controller is mis-judging. That is the case
     worth a flag: report it with the log lines.
   - If `PWR_ZONE` shows up, something else is loading the GPU or the machine is power limited.
4. **A/B: does a flag change how often the slow state happens?** It's a rare event (3/8), so it needs counts, not
   medians.
   - Alternate builds or flags ABAB… for **≥ 10 launches each**, with the same save, scene and settings, and the
     machine idle otherwise.
   - Discard the first 30 s, then take the median `mhz` and `ms_per_frame` of the stats lines over a fixed
     window, e.g. 60 s.
   - Call a run "slow" if its median `mhz` is below 70 % of the top step. This is the same as `at_max` < 20 %;
     on the M5 Max the slow paced runs sat at 40–80 % of the top clock.
   - Compare slow-run counts with Fisher's exact test. With 10 vs 10, a drop from 4 to 0 slow runs is p ≈ 0.09;
     from 5 to 0, p ≈ 0.03. Collect 15–20 each if the effect is smaller.
   - Report the present rate per run as well: a flag that keeps clocks up but doesn't change fps hasn't fixed
     anything a player sees.
   - Candidates to A/B this way:
     - the flag set above, default since #232: turn it off with `M4DX_UAV_TRACK=0 M4DX_LIST_CARRY=0
       M4DX_PRODUCER_NARROW=0 M4DX_QUEUE_THREADS=1` (all four switched off restore the previous default encoding);
     - `M4DX_FENCE_THREAD_PER_WAIT=1`, the pre-#197 blocking-wait fence threads. Check whether the slow-state
       runs all came after #197 (2026-12-05 20:09).

## Files

- `bench/gpufreq.h`, `bench/gpufreq.c`: IOReport clock sampler (header shared with clockbench).
- `bench/clockbench.m`: pattern benchmark. `all` runs the default set; patterns are `p60|free-<cbs><q|Q|g|e|n|p|L>`.
- `src/unix/src/gpufreq.rs`: `M4DX_STATS_GPUFREQ` (dlopen; nothing when off).
- `tools/trace/metal_trace.py perfstate`: Instruments perf-state track over time vs busy/gaps.
