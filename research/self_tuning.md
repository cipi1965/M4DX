<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Can M4DX choose its settings by itself? (25 Dec 2026)

Question: which `M4DX_*` settings need a different value per game, how could M4DX find it while the game runs, and how long would such a test take?
Machine: **M2 Pro, 16-core GPU (Apple8), macOS 27.2.1**, 1814x1178, Rosetta, unless stated. **[M]** measured, **[S]** simulated on our logs, **[D]** derived, **[G]** guess. 214 variables were read in the code; the results come from logs of 17-25 Dec.

## Short answer

1. **Don't build live trials with stored results per game. Decide per event, from facts M4DX already has:** per chunk, per Wait, per texture, per pipeline.
2. **No measured setting needs a per-game choice**, with one exception, the wait gate. Where a setting won in one game and lost in another, a finer rule replaced the choice every time (`M4DX_BARRIER_RELAX`, clear folding, joined passes with `auto`).
3. Only six switches keep the picture and all synchronisation and could change while a game runs: `STATE_DIET`, `BIND_DIET`, `QUEUE_CHUNK`, `QUEUE_CHUNK_US`, `QUEUE_PAR_CHUNKS`, `QUEUE_THREADS`. All six only change CPU work and commit times, and none has a proven fps gain.
4. Built from this: `M4DX_TUNE=1` (#362), a rule per cut position. Expect processor time and power from it, not fps.

## Families

| Family | Per-game choice? | What was found |
|---|---|---|
| Barriers | no | `BARRIER_RELAX` stays on everywhere: Hellblade +5.6 % fps, no loser known. The lost-wait fixes are correctness, not tuning |
| Helper chunks | no, per cut | The helper's work was thrown away: Artisan 100 %, Satisfactory 57-71 %, Returnal 50-82 %, HZD 14 % [M]. 12 cut positions hold 95 % of Returnal's chunks, and each is nearly always right or nearly always wrong |
| `QUEUE_CHUNK` | no | Sizes from 0 to 32 give the same commits in Artisan; Hellblade's calls are never cut; 0 costs HZD 6.5 % ±3.0 GPU cycles |
| State, bind and CPU diets | no | GPU-limited games gain no fps. `M4DX_CHUNKS=7` took 16 % off HZD's submit CPU and moved fps by 0.0 ±0.5 % |
| Wait gate | **yes, by a rule** | `hold`: Hellblade about +4 % fps, Satisfactory -10 % (with DLSS), HZD 0. See below |
| Async compute, vendor id | leave to the user | AMD ids switch async compute on in Unreal 4 games. Returnal +2.9 % ±1.3 with it, Hellblade -3.2 % ±1.0, Artisan -2.8 % ±0.3. The id also changes game features, so the picture can't be promised |
| Converter options | no | Rules that prove something work (leave out what a shader provably doesn't need). Vertex position maths must never differ per pipeline |
| Texture compression, load/store, clears | no | A fact decides each: GPU, format, usage, or what the texture was used for |
| Upscaling, half precision | never automatic | they change the picture |

## Signals

- **Best single signal: GPU backlog**, the share of time in which a finished-encoded frame waits for the GPU (`present_thread` ms / window ms). Hellblade with AMD ids 71-77 % in 12 launches, every other scene 98 % or more, except a menu that is probably capped at 60 fps (60 %).
  It fits the wait gate's result in all 7 scenes that have both sides. That is **one positive case**, so a hypothesis.
- **Second signal: Waits per frame that only the CPU can end and that are still open when they go to the GPU.** About one per frame in Hellblade, 0 in Satisfactory and HZD, 5-8 in Returnal, where the backlog is 100 % and nothing was measured.
- **Holding only those Waits** was tried (`M4DX_WAIT_GATE=cpu`, not merged) and failed its random test: 5 stalls of 4 s and one hang in 1,272 rounds. That was before #367. #387 (open) takes the idea up again on today's main.
- **Don't pick a winner by the stats' `gpu busy`.** Before #369 it read 75 % where the trace said 97 (HZD), and put two Hellblade settings in the wrong order. It still can't compare arms whose present path differs.
- Counts (Waits, calls, lists, encoders, timestamps, carried clears) are stable to about 0.5 % between 2 s windows and tell scenes apart: 573 of 601 windows matched the right one. They describe a **scene, not a game**: Satisfactory's menu and first save differ more than some games do.
- Counts are best at saying "this setting can do nothing here".

Reading a steady scene [G, limits from few scenes]:

| Backlog | Submit threads busy | Reading |
|---|---|---|
| 98 % or more | any | GPU is the limit: CPU settings can save power, not add fps |
| under 90 % | 90 % or more | the queue thread is the limit |
| under 90 % | under 60 % | the GPU runs dry between submits: look at when work is sent |
| under 90 %, fps constant at 30, 60, 120 | any | a cap: fps can't show a gain |

## How long an A/B inside one run must be

Blocks of 16 frames, 4 frames left out after each switch, ABBA order, 20 % trimmed mean of the paired differences. Smallest frame-time difference found 4 times out of 5 at 5 % false alarms, middle scene (worst scene in brackets) [D from logs of 5 games]:

| Trial | Standing | Moving |
|---|---|---|
| 10 s | 2.0 % (5.5) | 3.1 % (6.8) |
| 30 s | 0.9 % (2.4) | 1.5 % (3.3) |
| 60 s | 0.5 % (1.7) | 1.0 % (2.0) |
| 300 s | 0.2 % (0.7) | 0.4 % (0.8) |

- Half the difference takes four times as long. Blocks of 5 s need 20 to 60 times as long for the same answer: **block length matters more than statistics**, because frame times stop averaging out after about 0.5 s.
- First half A, second half B gives false alarms in 12-29 % of still trials and 38-100 % of walking ones. ABBA with short blocks gives 0-7 %.
- Clock steps are real: some launches ran whole at 620-830 MHz instead of 1,391-1,398. Log the clock and drop pairs that differ by over 2 %. No drift from heat was visible.
- Submit-thread time is up to 3 times noisier than frame time: use it to explain, not to decide.
- **Not proven:** that 4 frames are enough after a switch. The logs have one setting per launch.

## What others do

- **Mesa's Turnip** times render passes in two modes and learns the faster one, without game names. Its live-timing mode isn't the default, and its documentation warns of more fps variance, because it keeps trying the loser at random. ([source](https://github.com/chaotic-cx/mesa-mirror/blob/main/src/freedreno/vulkan/tu_autotune.cc), [documentation](https://docs.mesa3d.org/drivers/freedreno.html)) Its lock needs a difference of 30 %; ours are 1-5 %.
- **D3D12's background processing** lets a driver recompile while the game runs, at idle priority, as an extra version beside the original, and lets tools switch it off for fair comparisons. ([specification](https://microsoft.github.io/DirectX-Specs/d3d/BackgroundProcessing.html))
- Worth copying: a safe default that isn't the most frequent winner but the one whose wrong choice costs least; modes for off, measure only and frozen; every benchmark run with off or frozen.
- "Stop when it looks significant" picks a wrong winner in about 40 % of the cases without a difference [S].

## Why not trials

- One value per game is the wrong unit: it throws good chunks away with bad ones.
- A check for after-effects with a 0.5 % limit fires on noise in 62-75 % of 10 s trials.
- Extra long frames are hardly seen: a 2 % rise is found in 0-34 % of cases [S].
- Such a system needs scene keys, stored files and re-checks, for a list of settings without a known gain.

## Open

- Wait gate: the two signals above on more games, above all Returnal.
- `RT_COMPRESS`'s learned profile after a resolution change: the sizes of the same texture kind could carry it over. It would recognise 100 % of Satisfactory's compressible memory in the first session, 50 % of Hellblade's, 37 % of Artisan's, 18 % of Returnal's and 4 % of HZD's [S].
- Artisan's -2.8 % with AMD ids has no known cause.
