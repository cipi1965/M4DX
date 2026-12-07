<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# M2 Pro live Hellblade: Senua's Sacrifice, D3DMetal 3.0 vs M4DX main 50dd502 (2026-12-07, "before")

**Machine:** M2 Pro 16-core GPU (Apple8), 32 GB, macOS 27.0.1, CrossOver 26.3.
**Build:** M4DX main 50dd502 (build id `50dd50282406`), built on the M5 Max and copied to the M2 Pro. MSC 4.0b3 is
pinned through `M4DX_MSC_PATH`.

This is the "before" picture. The same series is meant to be rerun after the pending merges (#268 `M4DX_ENC_FOLD`,
#269, #272 and #273 have landed on main since).

Series: `out/m3vm4/hellblade/run-20261207-200725` on the M2 Pro, with 5 D and 5 M runs, interleaved
D M M D D M + M D D M. Before them came one warm-up run per arm, not scored.

## Summary

All numbers: **M2 Pro 16-core GPU (Apple8), 32 GB, macOS 27.0.1, CrossOver 26.3**, M4DX main 50dd502, build id
`50dd50282406`. Scene: Gioele's Continue checkpoint, the beach at the start of the game. 1814x1178 windowed
fullscreen, Gioele's settings (Performance preset), uncapped, V-sync off.

- **M4DX runs Hellblade.** It reaches the menu, loads the save and plays the checkpoint in every run, with the
  same image as D3DMetal (proof screenshots). There were 0 `MSC error` lines and no crash.
- **Speed: M4DX is 34 % slower than D3DMetal 3.0** (median of 5 runs each, standing at the checkpoint, untraced):

| arm | runs | fps (per run) | vs D3DMetal | frame time p50 / p99 ms | 1 % low fps | vs D3DMetal | Metal HUD GPU ms/frame | vs D3DMetal | gpufreq MHz |
|---|---|---|---|---|---|---|---|---|---|
| D D3DMetal 3.0 | 5 | **91.0** (88.4, 90.4, 91.0, 92.6, 91.6) | – | 10.97 / 15.8 | 58.1 | – | 10.66 | – | 1391 |
| M M4DX 50dd502 defaults | 5 | **60.1** (59.8, 60.8, 61.5, 59.4, 60.1) | **−33.9 %** | 16.61 / 25.0 | 38.7 | **−33.2 %** | 16.54 | **+55.2 %** | 1398 |

- **Both arms are GPU-bound**: frame time ≈ GPU time in both.
  - M4DX needs **+55 % GPU time per frame** at the same clock. Its own stats give 16.56 ms busy/frame,
    23.15 Mcycles/frame at 1398 MHz, 100 % at max clock.
  - The deficit is GPU work, not CPU, pacing or the present path.
  - For comparison, HZD on the same Mac was +16.8 % GPU with TS cpu (m2pro_live_2026-12-07.md). Hellblade
    (UE4.26, deferred) is a much worse case.
- **Hitches: no stutter beyond the lower frame rate.**
  - In the untraced 30 s windows, M4DX had 0–1 frames > 2× median per run, and D3DMetal 0–3.
  - M4DX's 13–26 frames > 25 ms per window are the tail of its 16.6 ms frames (max 35 ms, p99 25 ms), not
    stalls.
  - D3DMetal's traced frames classify as GPU-bound (hitch.py: 0 stalls in 10 windows).
- **Walking (W held 10 s) changes nothing:** the median frame time is 10.99 ms (D) vs 16.58 ms (M), the same
  −34 % as standing. HUD GPU time is ~10.7 vs ~16.5 ms.
- **No F arm.** #268 (`M4DX_ENC_FOLD=1`) was still open when the series ran on 50dd502. It is merged now and
  belongs in the "after" run.

## Results

### Untraced standing window (primary)

These are the 30 Metal HUD log lines (~30 s of per-frame intervals) that end ~2 s before each run's first trace
starts. Senua stands at the checkpoint, ~45–75 s after Continue, and nothing else runs.

M2 Pro 16-core GPU (Apple8), 32 GB, macOS 27.0.1, CrossOver 26.3; M4DX main 50dd502 (build id 50dd50282406)

| run | wall clock | frames | fps | p50 / p99 / max ms | 1 % low | >2× med / >25 ms | HUD GPU ms p50 | M4DX busy ms/frame | stats MHz | Mcycles/frame |
|---|---|---|---|---|---|---|---|---|---|---|
| s01-D | 20:15:01-20:15:29 | 2479 | 88.4 | 11.26 / 16.8 / 20.0 | 55.5 | 0 / 0 | 10.92 | – | – | – |
| s02-M | 20:21:09-20:21:38 | 1812 | 59.8 | 16.70 / 25.2 / 35.3 | 37.7 | 1 / 21 | 16.63 | 16.60 | 1398 | 23.21 |
| s03-M | 20:26:42-20:27:12 | 1834 | 60.8 | 16.44 / 25.0 / 30.2 | 38.4 | 0 / 18 | 16.36 | 16.34 | 1398 | 22.85 |
| s04-D | 20:32:15-20:32:41 | 2479 | 90.4 | 11.04 / 15.8 / 19.7 | 58.1 | 0 / 0 | 10.71 | – | – | – |
| s05-D | 20:38:17-20:38:43 | 2491 | 91.0 | 10.97 / 16.6 / 30.2 | 55.5 | 3 / 1 | 10.66 | – | – | – |
| s06-M | 20:44:16-20:44:45 | 1862 | 61.5 | 16.24 / 24.9 / 30.8 | 38.9 | 0 / 18 | 16.12 | 16.07 | 1398 | 22.47 |
| s07-M | 20:49:48-20:50:17 | 1800 | 59.4 | 16.79 / 25.5 / 26.4 | 38.7 | 0 / 26 | 16.72 | 16.72 | 1398 | 23.37 |
| s08-D | 20:55:19-20:55:45 | 2491 | 92.6 | 10.71 / 15.3 / 29.8 | 60.4 | 1 / 1 | 10.60 | – | – | – |
| s09-D | 21:01:30-21:01:56 | 2491 | 91.6 | 10.79 / 15.7 / 22.1 | 60.0 | 1 / 0 | 10.65 | – | – | – |
| s10-M | 21:07:29-21:07:58 | 1824 | 60.1 | 16.61 / 24.0 / 28.7 | 39.5 | 0 / 13 | 16.54 | 16.56 | 1398 | 23.15 |

**Run-to-run spread** is small: D 88.4–92.6 fps, M 59.4–61.5 fps. The arm gap is ~10× the spread.

**The untraced warm-ups agree.** They are single runs, the last ~40 s of a 60 s hold after Continue:
- D: 91.4 fps, p99 15.3 ms, 0 frames > 25 ms.
- M: 61.2 fps, p99 23.5 ms, worst frame 26 ms.

### Traced windows (Metal System Trace: 13 s standing, then 14 s with W held 10 s)

**Arm medians** (Metal HUD frame intervals inside the windows; gpufreq over both windows):

| arm | still fps | vs D | still p50 / p99 ms | walk fps | walk p50 / p99 ms | HUD GPU ms still | vs D | gpufreq MHz |
|---|---|---|---|---|---|---|---|---|
| D D3DMetal 3.0 | 88.5 (83.2, 88.5, 88.5, 90.6, 90.0) | – | 11.10 / 16.8 | 78.8 (73.8, 89.6, 89.6, 78.8, 77.4) | 10.99 / 17.1 | 10.72 | – | 1391 |
| M M4DX defaults | 55.1 (55.1, 55.3, 56.7, 54.6, 55.1) | −37.7 % | 16.91 / 26.0 | 55.4 (57.6, 48.3, 47.5, 55.4, 58.0) | 16.58 / 25.9 | 16.82 | +56.9 % | 1398 |

**presents.py + hitch.py on the D3DMetal runs** (Hellblade-silicon's method; first 2.5 s of each trace trimmed):

| run | window | presents.py fps | p50 / p99 ms | max ms | 1 % low | >2× med / >25 ms | hitch.py > 1.5× med: gpu / stall / mixed |
|---|---|---|---|---|---|---|---|
| s01-D | still | 84.4 | 11.76 / 16.3 | 32.8 | 49.0 | 2 / 2 | 1 / 0 / 3 |
| s01-D | walk | 88.4 | 11.34 / 17.5 | 33.5 | 46.5 | 4 / 3 | 13 / 0 / 5 |
| s04-D | still | 89.1 | 11.28 / 16.9 | 28.7 | 51.8 | 2 / 1 | 8 / 0 / 2 |
| s04-D | walk | 90.1 | 11.10 / 17.4 | 27.6 | 50.3 | 3 / 3 | 26 / 0 / 3 |
| s05-D | still | 89.6 | 11.17 / 16.2 | 29.0 | 53.1 | 2 / 2 | 2 / 0 / 2 |
| s05-D | walk | 90.3 | 11.13 / 16.7 | 25.5 | 53.7 | 2 / 2 | 9 / 0 / 3 |
| s08-D | still | 91.3 | 10.80 / 16.8 | 30.3 | 50.3 | 3 / 2 | 22 / 0 / 3 |
| s08-D | walk | 90.8 | 11.05 / 16.8 | 28.2 | 52.7 | 3 / 1 | 17 / 0 / 3 |
| s09-D | still | 90.9 | 10.93 / 17.0 | 26.1 | 53.4 | 2 / 1 | 35 / 0 / 2 |
| s09-D | walk | 90.1 | 11.10 / 17.1 | 84.2 | 41.4 | 2 / 2 | 23 / 0 / 5 |

**presents.py can't see M4DX's frames.** It finds **0 presents** in every M trace. M4DX presents through Metal 4,
and the trace's `metal-command-buffer-frame-assignment` table has no has-present row for them. So hitch.py can't
classify M4DX frames either.
- That is why the HUD's per-frame intervals are the common instrument for both arms.
- On D, presents.py and the HUD agree for the still windows (84.4 vs 83.2 … 90.9 vs 90.0 fps).
- The GPU interval exports of every trace are kept as `traces/*.tsv.gz` (M included) for a per-encoder look
  later.

**Why the traced windows are only secondary:**
1. **xctrace costs M4DX more.** Standing fps drops 2.7 % for D (91.0 → 88.5) but 8.3 % for M (60.1 → 55.1). So
   the traced gap (−37.7 %) overstates the real one (−33.9 %).
2. **Attaching or stopping the trace stalls the game.**
   - D gets one ~1.4 s frame in 3 of 5 walk windows (s01, s08, s09); the window starts as the previous trace
     finishes saving.
   - M gets the same 1.4 s frame (s03, s06: `present max=1444.70 ms` in M4DX's stats), plus two 270–420 ms
     frames in every traced window.
   - None of these appear without tracing (untraced windows and warm-ups: worst M frame 35 ms).
   - So the traced 1 % lows (D walk 5.6, M 7.6–7.7) and the HUD walk fps of D (73.8–78.8 in three runs, vs
     ~90 from presents.py) measure the tracer, not the game.
   - The median frame times p50/p99 are robust to this and agree with the untraced window.

### What M4DX does per frame (M4DX_STATS, untraced windows, median of 2 s windows, per presented frame)

- **Command structure:** ~105 compute/render encoders, ~482 barriers, 24 command lists, 2.5 submits, 7.5 commits,
  8.5 queue signals, 5 folded clears. No PSO creation and no MSC conversion while standing.
  - Walking creates 11 graphics PSOs per window, all MSC cache hits.
- **Why render passes end** (`pass_end`, per frame): new render targets 40, a barrier 31, end of command list 9,
  DSV clear 2.5, RTV clear 2, buffer copy 1.5, dispatch 1.
- **CPU side, ms per frame:**
  - submit thread 3.2, queue drain 2.0, present 1.5;
  - drawable wait 0.2 and queue wait 1.0, so the CPU is not the limit at 16.6 ms.
- **D3DMetal's own HUD counters** for the same scene: ~580–630 draws, ~88–91 dispatches, 15 clears, 134–272 copies
  per frame.

## Reading

- **This is a GPU-cost gap.** The GPU is at its top clock in both arms (gpufreq 1391 vs 1398 MHz; M4DX stats 100 %
  at max), and M4DX spends 16.5 ms of GPU per frame where D3DMetal spends 10.7.
- **The likely suspects are structural.** About 40 render-target switches and 31 barrier-forced pass ends per
  frame, on a tile-based GPU in a UE4 deferred renderer, mean extra load/store traffic per pass.
  - #268 (`M4DX_ENC_FOLD`, fewer compute-encoder boundaries), #269 (TS inline) and #272 (no shared-event signals)
    target this kind of overhead. Each measured −1 % to −4 % GPU on HZD.
  - Hellblade's gap is far larger than HZD's, so it is a better A/B target than HZD for pass/encoder work.
- **Not the cause:**
  - shader conversion: 0 MSC errors, no PSO creation while standing;
  - CPU submission: drawable and queue waits are small;
  - frame pacing: no stalls untraced.
- **Next:**
  1. **The "after" run.** Same clone, same script, main with #268/#269/#272, with an F arm (`M4DX_ENC_FOLD=1`) if
     it is still opt-in.
  2. **A Hellblade capture** for m4dx-replay on the M5 Max, so per-pass GPU time can be compared offline.
  3. **A per-encoder breakdown** from the kept `traces/s*-M_still.tsv.gz` against the D3DMetal ones.

## Method

**Bottle.** `m4dx-hellblade` is an APFS clone of Gioele's play bottle "Hellblade", made with
`cp -c -R Hellblade m4dx-hellblade` in `~/Library/Application Support/CrossOver/Bottles`. Free space dropped by
2.6 MB (`df` available 115,696,684 → 115,694,064 KiB). The original bottle was only read. Every preflight checks
that it still has its mods, its per-exe overrides and its BottleID.

Changes in the clone only (`out/m3vm4/hellblade/setup-clone.sh`, idempotent; backups in `hellblade/clone-backup/`):
- **New BottleID**, as m4dx-hzd got.
- **Mods off, so the game runs vanilla D3D12.**
  - `Binaries/Win64/winmm.dll` (OptiScaler), `dwmapi.dll` (sfstereo) and the `ue4ss/` folder are renamed
    `*.m4dx-off`. UE4SS has no proxy of its own: sfstereo loads it through `load_dll`.
  - `[Software\\Wine\\AppDefaults\\HellbladeGame-Win64-Shipping.exe\\DllOverrides]` (dwmapi, winmm) is removed
    from user.reg.
- **No crash dialogs.** `HKCU\Software\Wine\WineDbg ShowCrashDialog` was 1 in the original and is now 0, the value
  run-in-bottle.sh writes. It was written as a text edit (no Wine process started), plus run-in-bottle.sh's
  marker file. AeDebug `Auto=1` was already set.
- **Steam stays offline:** `loginusers.vdf` has `WantsOfflineMode=1`, as in the original.
- **Launch options.** The clone's `localconfig.vdf` LaunchOptions for 414340 are
  `-dx12 -ResX=1814 -ResY=1178 -WinX=0 -WinY=0 -unattended`.
  - The original's `-WinX=5654` places sfstereo's SBS window on the Beast, which wasn't connected.
  - `-unattended` makes UE show no message boxes.
- **Game settings are the bottle's own:** GraphicsPreset=Performance; sg.ViewDistance 2, AntiAliasing 0, Shadow 0,
  PostProcess 0, Texture 3, Effects 0, Foliage 2, Shading 0; Gioele's Engine.ini `[SystemSettings]`
  (r.GTSyncType=2, motion blur off, …); DLSS and FSR off; HDR off; WindowedFullscreen;
  **FrameRateLimit=0, bUseVSync=False (uncapped)**.
  - The game renders at 1814x1178, the built-in display in Wine's points. The HUD reports it as "Composited".
- **Same checkpoint every run.** Before every launch, SaveGames and the ini files are restored from pristine copies
  (sha256-checked), so a run always starts at the Continue checkpoint even if the game autosaved.
  - No run rewrote them.
  - The clone was put back to the pristine state at the end and is kept for the "after" run.

**M4DX install** (as `tools/hzd.sh install`): d3d12/dxgi/d3d11.dll from the build go next to
`HellbladeGame-Win64-Shipping.exe` (`Binaries/Win64`), and m4dxbridge.dll goes into system32. Every run
cmp-checks all four files.
- `tools/install-bottle.sh` wasn't used: it copies every PE DLL into system32, which would replace the builtin
  placeholders the D3DMetal arm loads.
- The build was made on the M5 Max from origin/main 50dd502 with `tools/build.sh` and copied to
  `out/m3vm4/wt-50dd502`, together with an arm64 `bench/gpufreq`.

**Launch.** Every run uses `tools/run-in-bottle.sh --bottle m4dx-hellblade 'C:\Program Files (x86)\Steam\steam.exe'
-silent -nofriendsui -applaunch 414340`, from the build tree.
- **Every arm** gets the bottle's own `[EnvironmentVariables]`: `WINEMSYNC=1 D3DM_BOUNDS_CHECK=0
  D3DM_ENABLE_METALFX=1`. run-in-bottle.sh calls wineloader directly, so cxbottle.conf isn't read. Every arm also
  gets `MTL_HUD_ENABLED=1 MTL_HUD_LOG_ENABLED=1` and nvapi disabled.
- **D = D3DMetal 3.0:** `CX_GRAPHICS_BACKEND=d3dmetal`, `CX_APPLEGPTK_LIBD3DSHARED_PATH=…/libd3dshared.dylib`,
  `WINEDLLOVERRIDES=d3d12,dxgi,d3d11=b;nvapi64,nvapi=d`, as live.sh's D arm.
- **M = M4DX defaults:** `M4DX_STATS=1 M4DX_STATS_GPUFREQ=1 M4DX_ALLOW_TEARING=1`,
  `M4DX_MSC_PATH=out/m3vm4/msc-4.0b3/lib/libmetalirconverter.dylib`, with
  `WINEDLLOVERRIDES=d3d12,dxgi,d3d11=n,b;nvapi64,nvapi=d`. `M4DX_TS_MODE=cpu` is already main's default
  (#266).

**Backend check, every run.** It looks at `lsof` of the game process and its log; all runs passed.
- D: 9–10 apple_gptk images, no M4DX image, no M4DX banner.
- M: 5 M4DX images, 0 apple_gptk; `m4dx: pe 50dd50282406 unix 50dd50282406`; stats lines;
  `m4dx: msc: …/msc-4.0b3/… (version 4.x, pre4=no)`; 0 `MSC error` lines. These were checked at the menu, after
  the load and after the window.

**One run** (`out/m3vm4/hellblade/hb.sh`, structure of live.sh):
1. **Menu and Continue.** OCR (Hellblade-silicon tools/ocr) waits for the title menu, then Return goes through
   keysafe with `KS_FRONT_ONLY=1` until the menu is gone (two clean looks).
2. **Warm-up.** 80 s at the checkpoint (Hellblade NOTES: warm ≥ 80 s).
3. **Still window:** a 13 s Metal System Trace standing still.
4. **Walk window:** a 14 s Metal System Trace with W held for 10 s from 4 s in.
5. **gpufreq** (`--ms 250`) runs over both windows.
6. A scoped copy of Gioele's xkill.sh kills the bottle's explorer.exe spin. It fired once per launch, ~45 s after
   start, before the menu.
7. **Kill:** only the clone's processes are killed (process group, its wineserver, files open in the bottle).

**Focus.** The game was only brought to the front from our own iTerm window or from the clone's own processes
(System Events, by process name). keysafe refused nothing.

**Metrics.**
- **Untraced window:** `hellblade/hbpre.py`.
- **Traced windows:** `hellblade/hbagg.py`, using Hellblade-silicon's `presents.py`/`hitch.py` (copies in
  `hellblade/tools/`, trace dir from `TRACES`). The aggregation follows liveagg.py: runs > 10 % off the median
  gpufreq clock would be dropped; none were.

**Launch history.**
- **First launch (20:02): preflight stopped, nothing changed.**
  - A screencapture probe to a dot-named file (`.probe.jpg`) fails on macOS 27: it reports "Failed to move
    screenshot" onto itself.
  - The `{unix id, name}` System Events query returned nothing while a system alert (UserNotificationCenter) was
    in front.
  - Fixed: the front app now comes from NSWorkspace (JXA, no Apple Events); activation is live.sh's System Events
    form; screenshots have plain names, with an ffmpeg `Capture screen 0` fallback.
- **Second launch:** at 20:07, with gpu.lock waited for (another session's replay rounds); the series ran
  20:08–21:11, then trace exports until 21:21.

**Cleanup.**
- **Screenshots:** 3 kept per arm (`s01-D_start/_end`, `s09-D_end`, `s02-M_start/_end`, `s10-M_end`), plus
  `warm-M_game.jpg`.
- **Traces:** the `.trace` bundles were deleted after export.
- **xctrace temp files:** xctrace also left one ~2 GB `instruments*.ktrace` per recording in the user temp dir
  (20 files, ~41 GB). Those were deleted, and hb.sh now deletes its own.
  - 27 older ones from 2026-12-06 (not this series, ~22 GB) are still there.
