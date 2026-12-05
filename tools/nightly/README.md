<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# M4DX nightly live tests

`nightly.py` tests `origin/main` on each Mac of the team: vkd3d-proton suite, plus the games installed on that Mac
(HZD, Returnal, ...). On a regression it bisects the merges since the last good run on that Mac and **proposes** a
revert. It never pushes, never posts to Slack, and never touches your own checkout, bottles or shared toolchains.

## How it works
- **No lockstep between Macs.** launchd starts the script every hour with `--when-idle`. It runs only when the
  Mac is idle (1-minute load average under `idle.max_load_per_cpu` x CPUs, and none of `idle.busy_processes`
  running: HZD, Returnal, wineloader, cargo, ninja, ffmpeg, ...) **and** `origin/main` has a commit this Mac
  hasn't tested. A Mac that was off or busy catches up when it's back; the run then covers every merge since.
- **Per-machine history.** Every run records the machine (chip, GPU cores, model, macOS build, CrossOver version)
  in `results.json`. Comparisons only use earlier runs of the same machine id (`<chip>-<LocalHostName>`).
  The **baseline** is the last run with status `ok` (or `accepted`); the bisect range is baseline..main.
- **Build.** A dedicated detached worktree (`paths.worktree`) is checked out at main and built with
  `tools/build.sh`. dxilconv/dxcompiler are rebuilt only when `tools/dxilconv/dxilconv-unix.patch` changes:
  builds are cached per patch hash in `<state>/dxilconv/<hash>/`, from an APFS clone of the DXC tree
  (`<state>/dxc-src`, reset to the patch's base commit each time) with `DXC`/`DXC_BUILD`/`DXILCONV_OUT`/
  `DXCOMPILER_OUT` overrides. Every test runs with `M4DX_DXILCONV_PATH`/`M4DX_DXC_PATH` pointing there, so
  `~/Developer/toolchains/dxilconv-*` is never used or overwritten.
- **vkd3d.** `tools/install-bottle.sh <bottle>` then `tools/run-vkd3d.py` (with `tools/bottle-watchdog.sh`
  running). Diff against the baseline's CSV: a test that passed there and doesn't now gets up to `solo_reruns`
  (3) solo reruns (`-j 1`); if it passes in any of them it's listed as flaky (`known_flaky`) or unstable and doesn't count. Only reproducible
  failures are regressions. A `known_flaky` test that still fails after the reruns is a warning, not a
  regression (`known_flaky_can_regress`): its pass rate is too low for a few reruns to decide. `rerun_all_new_failures = false` limits the reruns to `known_flaky`.
- **Games.** For each enabled `[[games]]` entry: install, then two separate series (#175):
  - **speed runs** (`record_speed`, `runs` of them; HZD: `record-hzd.sh --mode speed`): uncapped
    (`M4DX_ALLOW_TEARING=1`), nothing recorded. `tools/popcheck/gate.py baseline-stats -- today-stats` compares
    them (median presented fps, or GPU ms per frame once the stats lines carry it, #173; fails beyond
    `fps_drop_pct`, default 3 %). gate.py's INCONCLUSIVE (run-to-run spread as large as the limit) adds speed
    rounds, up to `max_extra_runs`, instead of deciding on noise.
  - **pop runs** (`record_pop`, `pop_runs` of them, only with `pops = true`; HZD: `--mode pop`): display-synced as
    the game asks (never forced to tear: tearing alone scores hundreds of pop tiles), still clip recorded,
    `tools/popcheck/popcheck.py` on it; fails when today's median pop tiles exceed the baseline's max-of-N
    (+ `pop_slack`).
  The record contract: `{run}.stats` (M4DX_STATS windows of the measured stretch), `{run}.void` when gameplay
  wasn't reached, and for pop runs the still clip. Returnal has speed runs only (`returnal-ab.sh` with
  `M4DX_ALLOW_TEARING=1` in its spec; its Metal-HUD GPU ms is recorded for information).
- **Void, never a failure.** A void run is retried once; two in a row make that check VOID. If the Mac sleeps
  during a run (wall clock vs monotonic clock), the run is interrupted, or the game is already running
  (`busy_pattern`: someone is using it; nothing is killed), the run is VOID: recorded, main is not marked as
  tested, and the next hourly attempt retries.
- **Bisect.** Over `git rev-list --first-parent baseline..main` (squash merges), binary search rerunning only
  the failing check (the regressed vkd3d tests, or only the game's speed runs or only its pop runs). During the bisect the test
  harness (`build.harness`: popcheck tools, game scripts, run-vkd3d, ...) is kept at today's main, so only the
  layer changes between steps. A void/inconclusive step stops the bisect and reports the range instead of
  guessing. The culprit goes in the summary as a ready-to-paste `proposed revert: <sha> <title>` line.
- **Output.** `<results>/<date>-<sha7>/`: `results.json`, `summary.md`, `vkd3d.csv` (+ solo/bisect CSVs),
  `games/<name>/` (`.stats`, `.void`, logs, `_popK.png`), `logs/` (build, dxilconv, vkd3d, watchdog,
  nightly.log). `<results>/latest` links to the newest real run. The one-paragraph summary is printed to stdout
  (progress goes to stderr), ready for a Claude session to post in #m4dx. Exit 0 ok/void/skip, 1 regression,
  2 error.

## Setup on a Mac
1. Prerequisites as for any M4DX build: `tools/env.sh` toolchains (llvm-mingw, MSC), Rust, meson, ninja, cmake,
   Python 3.11+, CrossOver, `gh` (only for `--publish`/`--coverage`), the vkd3d test binaries
   (`d3d12.exe` + `d3d12_tests.h` + the native CSV, from the PC session's draft release).
2. A test bottle only the nightly uses, e.g. an APFS clone of an existing test bottle:
   `cp -c -R ~/Library/Application\ Support/CrossOver/Bottles/m4dx-test ~/Library/Application\ Support/CrossOver/Bottles/m4dx-nightly`.
   (The DXC tree seed is `~/Developer/_ref/DirectXShaderCompiler`; if it's missing, build.sh clones it.)
3. `mkdir -p ~/.config/m4dx-nightly && cp tools/nightly/config.example.toml ~/.config/m4dx-nightly/config.toml`,
   then edit: `vkd3d.bottle`, `vkd3d.tests_dir`, and enable the games this Mac has:
   - **M5 Max (Matteo):** `hzd` (bottle `m4dx-hzd`, keysafe, `POPCHECK_SELECT`/`POPCHECK_DEV`/`POPCHECK_CROP` for
     the display).
   - **M2 Pro:** `hzd` if installed, `returnal` (bottle `m4dx-returnal`).
   - **M4 Mac mini:** vkd3d, plus whatever games its bottles have. Set `POPCHECK_DEV`/`POPCHECK_CROP` for its
     display (`ffmpeg -f avfoundation -list_devices true -i ""`).
   Game runs need Screen Recording and Accessibility permission for the process launchd starts (python3, ffmpeg,
   keysafe): run one game check by hand first from Terminal (`--force --only game:hzd`) and grant what macOS asks.
4. First run by hand: `tools/nightly/nightly.py --force`. It becomes the baseline. The first run on a Mac builds
   DXC (a few minutes) and has cold shader caches; if its numbers look off, run `--force` again and
   `--accept` the good one.
5. Other games (Hellblade, Satisfactory, ...): write a record script that follows the contract above (copy the
   `wait-gameplay.py` + `.stats`/`.void` handling of `tools/popcheck/record-hzd.sh`) and add a `[[games]]` block.

## Options
| option | |
|---|---|
| `--when-idle` | exit quietly unless the Mac is idle (launchd uses this) |
| `--force` | run even if main was already tested here |
| `--only vkd3d,game:hzd` | run only these checks |
| `--accept` | mark the latest run as the baseline (an accepted change, e.g. a correctness fix that costs fps) |
| `--publish` | **opt-in**: set a GitHub commit status `m4dx-nightly/<M2/M4/M5>` (success/failure/error, short description) on the tested main commit with `gh api`. Void runs publish nothing. |
| `--coverage` | read the `m4dx-nightly/*` statuses of recent main commits and alert (exit 1) when no Mac tested main for 24 h (`--any-hours`) or a GPU generation for 48 h (`--gen-hours`, `--generations M2,M4,M5`) |
| test options | `--main SHA`, `--good SHA`, `--bisect-only CHECK`, `--skip-build`, `--mock-games` (print the game commands and synthesize their output files), `--mock-vkd3d CSV`, `--mock-bad-from SHA` (+ `--mock-test NAME`, `--mock-bad-kind fps/pops`), `--mock-void-first`, `--rundir DIR`. Such runs are tagged `mock` and never become a real baseline. |

Example self-test of the bisect (no games, no builds; expects aca7269 as the culprit):
```sh
C=/tmp/nt/config.toml   # a config with its own paths.* and the games enabled
tools/nightly/nightly.py --config $C --main 8c417ea --mock-games --mock-vkd3d tests/results/vkd3d_m5max_2026-12-05-typedpad.csv --skip-build --no-fetch
tools/nightly/nightly.py --config $C --main 1acf089 --mock-games --mock-vkd3d tests/results/vkd3d_m5max_2026-12-05-typedpad.csv --skip-build --no-fetch --mock-bad-from aca7269 --mock-test test_clear_render_target_view
```

## Scheduling (launchd) — the Mac's owner decides; nothing installs it automatically
`com.m4dx.nightly.plist.in` is a user-agent template: hourly (`StartInterval` 3600), Aqua session only (games
need the GUI session), `ProcessType` Standard (Background would throttle CPU/IO and skew fps). To install:
```sh
REPO=~/Developer/d3d12-metal-layer; LOGDIR=~/m4dx-nightly; mkdir -p "$LOGDIR"
sed -e "s|@PYTHON@|$(command -v python3)|g" -e "s|@REPO@|$REPO|g" -e "s|@HOME@|$HOME|g" \
    -e "s|@CONFIG@|$HOME/.config/m4dx-nightly/config.toml|g" -e "s|@LOGDIR@|$LOGDIR|g" -e "s|@PUBLISH@||" \
    "$REPO/tools/nightly/com.m4dx.nightly.plist.in" > ~/Library/LaunchAgents/com.m4dx.nightly.plist
plutil -lint ~/Library/LaunchAgents/com.m4dx.nightly.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.m4dx.nightly.plist
launchctl kickstart gui/$(id -u)/com.m4dx.nightly        # optional: try once now
# remove: launchctl bootout gui/$(id -u)/com.m4dx.nightly && rm ~/Library/LaunchAgents/com.m4dx.nightly.plist
```
To publish commit statuses, replace `-e "s|@PUBLISH@||"` with `-e "s|@PUBLISH@|<string>--publish</string>|"`
(needs `gh auth login` with access to the repo). The script runs from `$REPO/tools/nightly/`; keep that
checkout on `main` (or point `@REPO@` at a clone used only for this) so the runner itself is current.
The Mac must be awake: with launchd's hourly attempts, a Mac that sleeps at night tests when it's next awake and
idle. `sudo pmset repeat wakeorpoweron MTWRFSU 03:00:00` wakes it nightly if its owner wants that.
Logs: `~/m4dx-nightly/launchd.{out,err}.log`; each run's summary also in `~/m4dx-nightly/latest/summary.md`.
