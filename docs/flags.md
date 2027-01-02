<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# M4DX flags

Flags are environment variables that change how M4DX works. **Most people need none:** the defaults are the best settings we have measured.
Flags are for special displays and features, for narrowing down a fault, and for development.

## How to set a flag

M4DX reads its flags while the game starts. After a change, quit the game and start it again.

- **In a CrossOver bottle** (every program in that bottle): quit the bottle's programs. Open `cxbottle.conf` in the bottle's folder, `~/Library/Application Support/CrossOver/Bottles/<bottle>/`, and add the flag under `[EnvironmentVariables]`:

  ```ini
  [EnvironmentVariables]
  "M4DX_HDR" = "1"
  ```

- **For one start from the Terminal:** put the flag in front of the command. It wins over the bottle's setting here:

  ```sh
  M4DX_HDR=1 tools/run-in-bottle.sh --bottle <bottle> game.exe
  ```

- **In a launcher script:** put `export M4DX_HDR=1` before the line that starts the game. If the game is started through Steam, quit Steam first: a Steam that is already running passes on its old settings.

To go back to the default, remove the flag. Where the grid says "any value", even `0` turns the flag on; everywhere else `0` is off.

## Flags you may want

| Flag | What you get | Good to know |
|---|---|---|
| `M4DX_ALLOW_TEARING=1` | No display sync in games with V-sync off | Can raise the frame rate; the picture can tear |
| `M4DX_DRAWABLES=2` | Less input delay | Costs frames if the GPU only just keeps up |
| `M4DX_HDR=1` | HDR output | Needs an HDR display and a game with HDR |
| `M4DX_VENDOR=nvidia` | DLSS in games that offer it only on NVIDIA. It runs on Apple's MetalFX | Also needs M4DX's `nvngx.dll` in the bottle ([NOTES.md](../NOTES.md), "DLSS -> MetalFX bridge") |
| `M4DX_STEREO=reproject` | 3D on a side-by-side display, computed from picture and depth | Costs less than `sbs`; edges of near objects can smear |
| `M4DX_STEREO=sbs` | 3D with both eyes really rendered | Costs much more GPU time |
| `M4DX_STEREO_DEPTH=70` | Weaker 3D effect; 100 is normal | Only with `M4DX_STEREO` |
| `M4DX_MSC_PATH=<file>` | Uses the Metal Shader Converter at this place | Only if M4DX doesn't find yours |

## All flags

**UNSAFE** marks values that remove synchronisation or checks. They exist for measuring only: wrong pictures, GPU faults or a crash of the whole Mac are possible.

- "Added" is the pull request that brought the flag, and its date. A default may have changed later.
- Measured effects come from single games on an M2 Pro or M5 Max. Expect others on your Mac.
- `not set` means: the flag does nothing until you give it a value.

<details>
<summary><b>Correctness: barriers, waits, shader behaviour</b> (38)</summary>

| Flag | Values | Default | What it does | When to use it, or the risk | Added |
|---|---|---|---|---|---|
| `M4DX_ECL_WIDE` | 1, 0 | 1 | The barrier between two submissions names every stage, so later draws really wait | 0 (this and the next four) only for comparison: waits can get lost, with wrong or flickering pixels | #360, 2026-12-25 |
| `M4DX_COPY_TAIL` | 1, 0 | 1 | Waits survive when a command list ends with one of M4DX's own copies or clears | As above | #356, 2026-12-25 |
| `M4DX_INPASS_SPLIT` | 1, 0 | 1 | Ends a render pass when a later draw needs what an earlier draw wrote from a shader | As above | #263, 2026-12-07 |
| `M4DX_PASS_WAR` | 1, 0 | 1 | Ends a render pass when a later draw overwrites what an earlier one reads | As above. Belongs together with `M4DX_INPASS_SPLIT` | #360, 2026-12-25 |
| `M4DX_SYNC_CHAIN` | 1, 0 | 1 | A resource transition also takes over the unmet waits of the transitions before it | As above | #360, 2026-12-25 |
| `M4DX_BARRIERS` | full, always, novis, none | full | Which barriers are sent to the GPU | `always` is slow and safe, for finding a missing barrier. **UNSAFE:** `novis`, `none` | #71, 2026-12-04 |
| `M4DX_BARRIER_RELAX` | 1, 0, or letters of `qcf` | 1 | Leaves out barriers that order nothing new | 0 adds them back: slower, for narrowing down a wrong picture | #308, 2026-12-12 |
| `M4DX_BARRIER_STAGES` | narrow, full | narrow | Vertex work waits only where vertex shaders read something | `full` adds waits, for narrowing down a wrong picture | #204, 2026-12-05 |
| `M4DX_READ_NOOP` | 1, 0 | 1 | No barrier between two read-only states | 0 adds barriers, as above | #282, 2026-12-08 |
| `M4DX_RR_NARROW` | 1, 0 | 1 | After drawing into a texture, only draws whose vertex side may read it wait | 0 adds waits, as above | #245, 2026-12-06 |
| `M4DX_PRODUCER_NARROW` | 1, 0 | 1 | A pending barrier goes only to later work of its own kind | 0 adds waits, as above | #216, 2026-12-06 |
| `M4DX_LIST_CARRY` | 1, 0 | 1 | A command list starts from the barrier state of the list before it | 0 is not safer: a sync test could fail with it off | #216, 2026-12-06 |
| `M4DX_UAV_TRACK` | 1, 0 | 1 | UAV barriers wait only for stages that used UAVs. Off by default if `M4DX_ENCODE_ASYNC` isn't `queue` | 0 adds waits, for narrowing down a wrong picture | #214, 2026-12-06 |
| `M4DX_UAV_IN_PASS` | 1, 0 | 1 | A UAV barrier can stay inside a render pass | 0 ends the pass more often | #209, 2026-12-06 |
| `M4DX_UAV_SCAN` | 1, 0 | 1 | Looks in DXIL shaders for UAV writes | 0 assumes every shader that can write does | #209, 2026-12-06 |
| `M4DX_DXBC_SCAN` | 1, 0 | 1 | The same for older shaders (shader model 4 and 5) | 0 assumes they use UAVs | #297, 2026-12-09 |
| `M4DX_DXBC_BINDINGS` | 2, 1, 0 | 2 | Reads from older shaders which resources they use. 1: only for `M4DX_RT_COMPRESS` | 0 assumes they read everything | #310, 2026-12-12 |
| `M4DX_PASS_KEEP` | 1, b, l, 0 | 1 | Barriers and state-only lists that don't affect a render pass no longer end it. `b`, `l`: only one of the two | 0 ends passes more often: slower | #297, 2026-12-09 |
| `M4DX_PASS_CARRY` | 1, 0 | 1 | A render pass can go on in the next command list | 0 ends it at every list | #208, 2026-12-05 |
| `M4DX_ENC_FOLD` | 1, 0 | 1 | Copies and clears share one compute encoder | 0 gives each its own: slower | #268, 2026-12-07 |
| `M4DX_ECL_IDLE` | 1, 0 | 1 | No barrier at the start of a submission if the queue is idle | 0 always sends it | #187, 2026-12-05 |
| `M4DX_GPU_EVENT` | 1, 0 | 1 | Fences signal other queues without Metal's shared events | 0 is the older, slower way | #272, 2026-12-07 |
| `M4DX_GPU_EVENT_FLUSH` | 1, 0 | 1 | Sends outstanding fence signals before a wait that may block | **UNSAFE:** 0, waits can be dropped | #315, 2026-12-13 |
| `M4DX_GPU_EVENT_WAITS` | 1 | off | Queue waits go back to non-shared events, as before #367. For measuring only | **UNSAFE:** the game can stand still for 4 s, and work behind the wait then runs too early | #367, 2026-12-25 |
| `M4DX_FORWARD_ORDER` | 1, 0 | 1 | A fence signal goes out only after the queue's older ones | **UNSAFE:** 0 | #291, 2026-12-08 |
| `M4DX_LIST_SYNC` | 0, 1 | 0 | Every command list waits for all earlier work | 1 is slow; shows whether a fault is missing synchronisation | #169, 2026-12-05 |
| `M4DX_SYNC` | 0, 1 | 0 | Waits for the GPU after every submission | Very slow; for the same question | #26, 2026-12-04 |
| `M4DX_TEX_ZERO` | 1, 0 | 1 | Clears new colour and depth targets once | 0 can show garbage or leave the picture black | #338, 2026-12-23 |
| `M4DX_CALL_POOL` | 1, 0 | 1 | Frees Metal's temporary objects after every call | **UNSAFE:** 0 can break GPU waits, in other programs too | #258, 2026-12-07 |
| `M4DX_SAMPLER_REDUCTION` | 1, 0 | 1 | Minimum and maximum samplers | 0 filters them as ordinary samplers: wrong results | #150, 2026-12-05 |
| `M4DX_RAW_BOUNDS` | lite, full, 0 | lite | Bounds checks for raw and structured buffers | `full` also covers accesses D3D12 leaves undefined. **UNSAFE:** 0 | #313, 2026-12-12 |
| `M4DX_TYPED_PAD` | 1, 0 | 1 | Corrects the start of typed buffer views | **UNSAFE:** 0 reads the wrong elements | #142, 2026-12-05 |
| `M4DX_MIN_LOD` | 0, 1 | 0 | Applies a view's minimum mip level to every kind of read | For games that need it. About 1 % more GPU time measured in one game | #158, 2026-12-05 |
| `M4DX_CUSTOM_BORDER` | 0, 1 | 0 | Exact sampler border colours that Metal lacks | For games with wrong colours at texture borders. Costs GPU time | #168, 2026-12-05 |
| `M4DX_TYPED_BOUNDS` | 0, 1 | 0 | Exact bounds for typed buffers | For games that rely on them. About 1 % more GPU time | #159, 2026-12-05 |
| `M4DX_FAST_DIV` | 2, 1, 0 | 2 | Shorter divisions in older (DXBC) shaders, as precise as D3D asks. 1: compute shaders only, 0: off | 0 costs GPU time. Last digits can differ | #368, 2026-12-25 |
| `M4DX_TYPED_UNTYPED` | 0, 1 | 0 | Typed reads of untyped buffer views return data instead of 0 | For games that rely on undefined behaviour. About 2 % more GPU time | #166, 2026-12-05 |
| `M4DX_DXIL_REWRITE` | bit mask, decimal or 0x hex | all but the four above | Which shader corrections run | **UNSAFE:** a mask can leave out bounds checks | #145, 2026-12-05 |
| `M4DX_MSC_FLAGS` | bit mask, decimal | 525 | Compatibility flags for Apple's shader converter | **UNSAFE:** without bit 0 there are no bounds checks | #26, 2026-12-04 |

</details>

<details>
<summary><b>Speed, smoothness and display</b> (33)</summary>

| Flag | Values | Default | What it does | When to use it, or the risk | Added |
|---|---|---|---|---|---|
| `M4DX_ALLOW_TEARING` | 0, 1 | 0 | Games that ask for no V-sync are shown without display sync | 1 can raise the frame rate, but the picture can tear | #151, 2026-12-05 |
| `M4DX_DRAWABLES` | 3, 2 | 3 | Pictures waiting for the display | 2 lowers input delay, but costs frames when the GPU only just keeps up | #260, 2026-12-18 |
| `M4DX_FRAME_LATENCY` | on, 0 | on | Keeps the game from running too many frames ahead | 0 adds input delay | #121, 2026-12-04 |
| `M4DX_HDR` | 0, 1 | 0 | HDR10 and scRGB output | For HDR displays; the game must offer HDR | #312, 2026-12-13 |
| `M4DX_HDR_MAX_NITS` | number | from the display | Peak brightness reported to the game | If the game's HDR picture is too bright or too dark | #312, 2026-12-13 |
| `M4DX_DXGI_OUTPUTS` | 1, 0 | 1 | Tells the game which monitors exist | 0 only if a game trips over the list | #300, 2026-12-10 |
| `M4DX_MACVIEW` | auto, macdrv, appkit | auto | How the picture gets into the Wine window | Only if the window stays black | #251, 2026-12-06 |
| `M4DX_PRESENT_PACE` | 1, 0 | 1 | Holds a game with V-sync to the display's rate even when the window is hidden | 0 lets a hidden game run at full power | #260, 2026-12-18 |
| `M4DX_PRESENT_QUEUE` | thread, early, auto, inline, 0 | thread | Shows pictures from a thread of its own. `early`: that thread queues the picture before the frame is finished (fewer late pictures in one game, being tested). `auto`: `early`, or the default way for a frame that might be stuck behind more than GPU work (being tested; the default way if `M4DX_WAIT_GATE` is 0 or owner). `inline`: from the game's thread. 0: the old way | 0 can hold a game to a fraction of the display's rate | #314, 2026-12-13 |
| `M4DX_WAIT_GATE` | auto, 0, 1, owner, hold | auto | Holds a queue's wait on the processor if only the processor can end it; a wait for another queue's work goes to the GPU at once. `auto` starts this when a game makes the first such wait, and changes nothing in other games. `1`: from the start | 0 if a game stutters. `owner`, `hold`: for measuring; `hold` holds every wait, about 4 % faster in one game, 10 to 15 % slower in another | #257, 2026-12-07 |
| `M4DX_WAIT_SKIP_REACHED` | 0, 1 | 0 | A wait for a value that is already reached returns at once | No gain shown yet | #230, 2026-12-06 |
| `M4DX_QUEUE_THREADS` | 1 to 16 | 2 | Threads that encode one submission | More than 2 has shown no clear gain | #212, 2026-12-06 |
| `M4DX_TUNE` | 0, 1 | 0 | The helper thread of `M4DX_QUEUE_THREADS` only gets work that is usually of use | Less processor time in the three games measured, same frame rate | #362, 2026-12-25 |
| `M4DX_QUEUE_CHUNK` | number, 0 | 8 | Sends work to the GPU after this many encoders | 0 sends everything at once: slower in tests | #210, 2026-12-05 |
| `M4DX_QUEUE_PAR_CHUNKS` | 1 to 64 | 2 | Pieces of work per encoding thread | Not compared yet | #212, 2026-12-06 |
| `M4DX_ENCODE_ASYNC` | queue, 0, 1 to 32 | queue | Where command lists are translated: on a queue thread, when the list is closed (0), or in a pool of n threads | Others are slower, and change the defaults of `M4DX_UAV_TRACK` and `M4DX_TS_MODE` | #208, 2026-12-05 |
| `M4DX_STATE_DIET` | 0, 1 | 1 | Doesn't set render state again that is already set | Less processor work; no gain in frame rate shown yet | #255, 2026-12-07; on by default since #363 |
| `M4DX_TABLE_DIET` | 0, 1 | 1 | Doesn't write a value again that the argument table already holds | Less processor work; no gain in frame rate shown yet | #363, 2026-12-25 |
| `M4DX_CLEAR_FOLD` | 1, b, l, 0 | 1 | Clears become part of other passes. `b`: batches them. `l`: carries them to the next list | 0 is slower | #299, 2026-12-10 |
| `M4DX_DEFER_CLEARS` | 1, 0 | 1 | A clear waits for the pass that can take it over | 0 is slower and turns `M4DX_CLEAR_FOLD` off | #188, 2026-12-05 |
| `M4DX_SAME_RTS` | 1, 0 | 1 | Setting the same render targets again doesn't end the pass | 0 is slower | #209, 2026-12-06 |
| `M4DX_QUERY_IN_PASS` | 1, 0 | 1 | Occlusion queries don't end the pass | 0 is slower | #138, 2026-12-05 |
| `M4DX_DISCARD` | 1, 0, 2 | 1 | Doesn't load contents the game has discarded. 2: also after aliasing barriers | 0 loads everything: try it if old or garbled pixels show up | #211, 2026-12-06 |
| `M4DX_TS_MODE` | cpu, cb, now | cpu | How GPU timestamps are read back | The others are slower | #243, 2026-12-06 |
| `M4DX_TS_INLINE` | 1, 0 | 1 | Writes timestamps inside the running encoder | 0 is slower | #269, 2026-12-07 |
| `M4DX_TS_MERGE` | auto, 0, reuse, pass | auto | Render passes go on over GPU timestamps the game takes between draws. `reuse`, `pass`: for measuring | About 5 % faster in one Unreal 5 game, no measurable change in three others; a timestamp in the middle of a pass gets a value worked out from the draws before it. Only works together with `M4DX_ECL_WIDE`, `M4DX_COPY_TAIL`, `M4DX_INPASS_SPLIT`, `M4DX_PASS_WAR` and `M4DX_SYNC_CHAIN` (all on by default); off if one of them is 0 | default since 2026-12-31; #370 |
| `M4DX_EI_CARRY` | 0, 1 | 0 | A command list that starts with an indirect draw may continue the previous list's pass | For measuring with `M4DX_TS_MERGE=pass`; `auto` has its own rule. Needs the same five flags | #370, 2026-12-26 |
| `M4DX_EI_HOIST` | 0, 1 | 1 | Prepares the records of ExecuteIndirect draws together before the render pass, instead of ending the pass at each | 0 is much slower in Resident Evil 4 | #405, 2026-12-31 |
| `M4DX_ONE_PRODUCER` | 0, 1 | 0 | A render pass ends with one barrier instead of two, so the next pass can start its vertex work earlier | For measuring | 2027-01-01 |
| `M4DX_COMPUTE_PRODUCER` | 0, 1 | 0 | Vertex work that waits for compute work no longer waits for the pixel work of earlier passes as well | For measuring | 2027-01-02 |
| `M4DX_TEXTURE_ARRAYS` | 1, 0 | 1 | A one-slice array view can also be read by a shader that declares a plain Texture2D (D3D12 allows it, Metal doesn't). Such views are made in both forms; off with `M4DX_CUSTOM_BORDER=1` and `M4DX_STEREO` | 0 brings back Resident Evil 4's too bright menu and wrong shadows on an M2 Pro. 0 saves a little CPU time in descriptor copies; no measured loss is certain (M2 Pro: -2.3 % to +0.2 % in four scenes, all within the spread). Captures made with 1 may not replay | default since 2027-01-02; #406 |
| `M4DX_RT_COMPRESS` | 1, 0, 2, 3 | 1 | Keeps more render targets compressed, learned per game from earlier runs. 2: also on GPUs that don't need it | 0 if a picture is wrong. 3 ignores what was learned: testing only | #292, 2026-12-08 |
| `M4DX_RT_COMPRESS_SELF` | 0, 1 | 0 | Keeps render targets compressed that a draw reads while drawing into them; finds out by itself which ones need it | Less GPU time on M2/M4 GPUs in games that do this, little CPU time in others | #381, 2026-12-26 |
| `M4DX_TEX_USAGE_NARROW` | 1, 0, 2, 3 | 1 | Keeps textures compressed by not asking for format views | 2 and 3 can give wrong pictures | #267, 2026-12-07 |
| `M4DX_TEX_NARROW_SRGB` | 1, 0 | 1 | The same for textures that differ only by sRGB | 0 is slower | #305, 2026-12-10 |
| `M4DX_GS_PASSTHRU` | 1, 0 | 1 | Runs simple geometry shaders as vertex shaders | 0 is slower | #307, 2026-12-11 |
| `M4DX_PSO_CACHE` | 1, 0 | 1 | Finds converted shaders sooner and shares equal pipelines | 0 lengthens loading | #200, 2026-12-05 |
| `M4DX_PSO_ARCHIVE` | 0, 1, or a folder | 0 | Also keeps finished pipelines on disk (1: `~/Library/Caches/M4DX/pso`) | Helps when Metal's own cache is empty. About 70 KB per pipeline; the first run is slower | #200, 2026-12-05 |
| `M4DX_PSO_PRIO` | 0, 1, or -1 to -31 | 0 | Raises low-priority threads while they create a pipeline (1: to -20) | For games that compile shaders on their lowest-priority threads | #354, 2026-12-25 |

</details>

<details>
<summary><b>Upscaling and GPU identity</b> (7)</summary>

| Flag | Values | Default | What it does | When to use it, or the risk | Added |
|---|---|---|---|---|---|
| `M4DX_VENDOR` | amd, apple, nvidia | amd | GPU maker the game sees | `nvidia` for games that offer DLSS only on NVIDIA. Games may turn other features on or off | #318, 2026-12-13 |
| `M4DX_NGX_SCALE` | 0.33 to 1 | set by the DLSS mode | Render size that M4DX suggests for every DLSS mode | Lower is faster and softer | #331, 2026-12-23 |
| `M4DX_FX` | 1, 0 | 1 | 0 leaves the upscaling step out | Diagnosis only | #331, 2026-12-23 |
| `M4DX_FX_AUTO_EXPOSURE` | 0, 1 | 0 | MetalFX sets the exposure itself if the game asks for it | 1 made grass flicker in one game | #331, 2026-12-23 |
| `M4DX_FX_DYNAMIC` | automatic, 0, 1 | automatic | Tells MetalFX that the render size can change | 0 is wrong for games with dynamic resolution | #331, 2026-12-23 |
| `M4DX_FX_JITTER` | x,y | 1,1 | Factor on the camera jitter | To check the sign in a new game | #331, 2026-12-23 |
| `M4DX_FX_MV` | x,y | 1,1 | Factor on the motion vectors | To check their scale in a new game | #331, 2026-12-23 |

</details>

<details>
<summary><b>3D output</b> (49)</summary>

| Flag | Values | Default | What it does | When to use it, or the risk | Added |
|---|---|---|---|---|---|
| `M4DX_STEREO` | 0, mono, reproject, sbs | 0 | Side-by-side 3D. `reproject`: second view computed from picture and depth. `sbs`: both eyes rendered. `mono`: the same picture twice | Needs a side-by-side display, about twice as wide as normal. `sbs` costs much more GPU time | #273, 2026-12-07 |
| `M4DX_STEREO_DEPTH` | percent | 100 | Strength of the depth | Lower it if 3D is tiring | #275, 2026-12-07 |
| `M4DX_STEREO_SWAP` | 0, 1 | 0 | Swaps the eyes (`reproject` only) | If near and far look reversed | #275, 2026-12-07 |
| `M4DX_STEREO_LEFT_SHARE` | 0 to 1 | 0 | Share of the shift given to the left eye (`reproject` only) | 0.5 halves the smears at edges; about 3 % fewer frames in one game | #295, 2026-12-09 |
| `M4DX_STEREO_IPD` | mm | 63 | Distance between your eyes | Fine tuning | #275, 2026-12-07 |
| `M4DX_STEREO_SCREEN_CM` | cm | 389 | Width of the picture as you see it | Set it to your display's width | #275, 2026-12-07 |
| `M4DX_STEREO_MAX_DISP` | share of the picture width | from the two above | Largest shift between the eyes | Replaces the two above | #275, 2026-12-07 |
| `M4DX_STEREO_ZPD` | game units | not set | Distance that appears at the screen; without it, `M4DX_STEREO_ZPD_NEAR` decides | If everything floats in front of or behind the screen | #275, 2026-12-07 |
| `M4DX_STEREO_ZPD_NEAR` | number | 20 | The same, as a multiple of the game's near plane | As above | #325, 2026-12-19 |
| `M4DX_STEREO_UNIT_CM` | any value | not set | Use the fixed distance (`M4DX_STEREO_ZPD`, else 4) instead of the near plane. The number itself is ignored | Rarely needed | #316, 2026-12-13 |
| `M4DX_STEREO_POP` | number | 0.35 | How far things may stand out of the screen | Lower for comfort | #276, 2026-12-07 |
| `M4DX_STEREO_POPOUT` | number | 0.35 | Older name of `M4DX_STEREO_POP`, which wins |  | #275, 2026-12-07 |
| `M4DX_STEREO_KNEE` | number, 0 | 1 | Softens the limit set by `M4DX_STEREO_POP` | 0 is a hard limit | #275, 2026-12-07 |
| `M4DX_STEREO_PLACE` | 0, 1 | 0 | Moves the game's window to the 3D display | For games without a monitor setting | #323, 2026-12-18 |
| `M4DX_STEREO_MODULES` | exe, all | exe | Which parts of the game get to see the one-eye monitor | `all` for games whose engine is in DLLs | #323, 2026-12-18 |
| `M4DX_STEREO_MONITOR_X` | x position | not set | Picks the 3D display by its left edge | With several wide displays | #273, 2026-12-07 |
| `M4DX_STEREO_MIN_ASPECT10` | number | 28 | Smallest width/height, times 10, that counts as a 3D display | If yours isn't found | #273, 2026-12-07 |
| `M4DX_STEREO_CUT_QUEUES` | all | the queue that presents | Where M4DX looks for the 3D scene | `all` for games that render on another queue, if 3D stays flat | #323, 2026-12-18 |
| `M4DX_STEREO_CAMERA` | WxH | learned | Size of the game's main picture (`sbs`) | If the size isn't recognised | #276, 2026-12-07 |
| `M4DX_STEREO_NEAR_CM` | cm | 10 | The game's near plane, for reading its depth (`reproject`) | If the depth looks too strong or too flat | #275, 2026-12-07 |
| `M4DX_STEREO_NEAR_AUTO` | 0, 1 | 0 | Finds the near plane by itself | Try it before setting the value | #316, 2026-12-13 |
| `M4DX_STEREO_NEAR_SCAN` | 0, 1 | 0 | Finds the near plane but only logs it | Diagnosis | #316, 2026-12-13 |
| `M4DX_STEREO_NEAR_EVERY` | frames | 60 | How often it looks | Diagnosis | #316, 2026-12-13 |
| `M4DX_STEREO_CLIP` | d3d, gl | detected | Depth convention of the game, for the search | If the search finds nonsense | #316, 2026-12-13 |
| `M4DX_STEREO_DEPTH_REVERSED` | 0, 1 | detected | Direction of the depth buffer | If near and far are mixed up | #275, 2026-12-07 |
| `M4DX_STEREO_FILL` | 3, 2, 0 | 3 | How gaps beside objects are filled (`reproject`) | Picture tuning | #275, 2026-12-07 |
| `M4DX_STEREO_STEPS` | 1 to 64 | 12 | Search steps per pixel | More is finer and slower | #275, 2026-12-07 |
| `M4DX_STEREO_BISECT` | 0 to 12 | 3 | Refining steps per pixel | As above | #319, 2026-12-16 |
| `M4DX_STEREO_AA` | 0 to 8 | 0 | Smooths object edges, radius in pixels | Costs GPU time | #325, 2026-12-19 |
| `M4DX_STEREO_RESAMPLE` | cubic, linear | cubic | How the shifted picture is sampled | `linear` is softer | #319, 2026-12-16 |
| `M4DX_STEREO_ENVG` | number | 16 | How steep the depth may get at edges | Picture tuning | #275, 2026-12-07 |
| `M4DX_STEREO_EMA` | 0 to 1 | 1 | Weight of the newest frame's depth | Below 1, moving objects lag behind | #275, 2026-12-07 |
| `M4DX_STEREO_CURMED` | 0, 1 | 0 | Median filter on the depth | Picture tuning | #275, 2026-12-07 |
| `M4DX_STEREO_UI_THRESH` | 0 to 1 | 0.0078 | From which opacity a pixel counts as menu or HUD | If parts of the HUD get depth | #275, 2026-12-07 |
| `M4DX_STEREO_EDGE` | clamp, black, window | clamp | What the missing strip at the screen edge shows | `window` is a straight black band | #316, 2026-12-13 |
| `M4DX_STEREO_EDGE_RAMP` | pixels | 3 | Soft edge of that band | With `window` | #325, 2026-12-19 |
| `M4DX_STEREO_EDGE_SHRINK` | pixels per frame | 0.25 | How fast that band gets narrower | With `window` | #325, 2026-12-19 |
| `M4DX_STEREO_CURSOR` | 1, 0 | 1 | Draws the mouse pointer in both eyes (`reproject`) | 0 if there are two pointers | #275, 2026-12-07 |
| `M4DX_STEREO_HOLD` | 1, 0 | 1 | Uses the last scene if one is missing | 0 shows that frame flat | #325, 2026-12-19 |
| `M4DX_STEREO_MID_SNAP` | 1, 0 | 1 | Can catch the scene in the middle of a command list | 0 can lose the 3D effect | #325, 2026-12-19 |
| `M4DX_STEREO_TWIN_POST` | 1, 0 | 1 | The right eye has its own post-processing targets (`sbs`) | 0 can show ghosts or wrong colours | #325, 2026-12-19 |
| `M4DX_STEREO_RERUN_SHARED` | 1, 0 | 1 | The right eye repeats passes into shared targets (`sbs`) | As above | #325, 2026-12-19 |
| `M4DX_STEREO_TWIN_INIT` | 1, 0 | 1 | The right eye's textures start as copies of the left's (`sbs`) | As above | #325, 2026-12-19 |
| `M4DX_STEREO_INTERLEAVE` | 1, 0 | 1 | Right-eye work runs after each command list, not at the end (`sbs`) | 0 can cause flashes | #325, 2026-12-19 |
| `M4DX_STEREO_PRE_DISPATCH` | 0, 1 | 0 | The right eye also repeats early compute work (`sbs`) | 1 can run simulations twice per frame | #325, 2026-12-19 |
| `M4DX_STEREO_PREV_SHIFT` | 1, 0 | 1 | Corrects the right eye's motion vectors (`sbs`) | 0 blurs or smears in motion | #303, 2026-12-10 |
| `M4DX_STEREO_EAGER` | 1, 0 | 1 | Prepares right-eye pipelines early (`sbs`) | 0 can leave holes | #325, 2026-12-19 |
| `M4DX_STEREO_SYNC` | 0, 1 | 0 | Waits for right-eye pipelines (`sbs`) | 1 stutters, but nothing is missing | #276, 2026-12-07 |
| `M4DX_STEREO_THREADS` | number | 4 | Threads that prepare them (`sbs`) |  | #276, 2026-12-07 |

</details>

<details>
<summary><b>Diagnosis and logs</b> (63)</summary>

| Flag | Values | Default | What it does | When to use it, or the risk | Added |
|---|---|---|---|---|---|
| `M4DX_FAULTLOG` | on, 0, or a file | on | Keeps a history of GPU memory and writes it after a GPU error or a stall (`~/Library/Caches/M4DX/gpufault`) | Attach the file to a bug report. Costs next to nothing | #337, 2026-12-23 |
| `M4DX_STATS` | 0, 1, 2 | 0 | Counters every 2 seconds. 2: also time per operation | Small processor cost | #71, 2026-12-04 |
| `M4DX_STATS_OPS` | 1 | 0 | Time per operation, with `M4DX_STATS` | As above | #196, 2026-12-05 |
| `M4DX_STATS_CALLS` | 1 | 0 | Counts Metal calls, with `M4DX_STATS` | As above | #253, 2026-12-07 |
| `M4DX_STATS_GPUFREQ` | 1 | 0 | GPU clock, with `M4DX_STATS` | As above | #241, 2026-12-06 |
| `M4DX_PASSLOG` | file | not set | Every pass and barrier, for `tools/replay/passlog.py` | Slows the game and grows fast | #189, 2026-12-05 |
| `M4DX_TRACE` | 0, 1 | 0 | Text log of M4DX's work | Slow | #17, 2026-12-04 |
| `M4DX_TRACE_VIEW` | 0, 1 | 0 | Logs the window's views |  | #71, 2026-12-04 |
| `M4DX_IDLE_PROBE` | 0, 1, 2, 3 | 0 | Finds out what the GPU was waiting for. 2 and 3 say more |  | #235, 2026-12-06 |
| `M4DX_IDLE_PROBE_US` | microseconds | 20 | Shortest gap it counts | With `M4DX_IDLE_PROBE` | #235, 2026-12-06 |
| `M4DX_WAIT_CHECK` | 0, 1 | 0 | Reports queue waits that never end | Changes the timing | #257, 2026-12-07 |
| `M4DX_PRESENT_LOG` | 0, 1 | 0 | When pictures reached the display, and how many never did |  | #314, 2026-12-13 |
| `M4DX_PRESENT_TRACE` | 0, 1 | 0 | Display timing every 2 seconds |  | #260, 2026-12-18 |
| `M4DX_PRESENT_TRACE_PRES` | 0, 1 | 0 | Adds the presentation layer to it | With `M4DX_PRESENT_TRACE` | #260, 2026-12-18 |
| `M4DX_PRESENT_VERIFY` | 0, 1 | 0 | Checks that frames are shown in order | Test programs only | #237, 2026-12-06 |
| `M4DX_HDR_LOG` | 0, 1 | 0 | Logs HDR decisions |  | #312, 2026-12-13 |
| `M4DX_NGX_LOG` | 0, 1 | 0 | Logs the DLSS bridge |  | #331, 2026-12-23 |
| `M4DX_RT_COMPRESS_LOG` | 0, 1 | 0 | Logs every decision of `M4DX_RT_COMPRESS` |  | #292, 2026-12-08 |
| `M4DX_VERIFY_COPIES` | 0, 1 | 0 | Compares copies with their source | Very slow | #26, 2026-12-04 |
| `M4DX_CAPTURE` | folder | not set | Records frames for `m4dx-replay` | Large files; contains the game's data, don't share it | #176, 2026-12-05 |
| `M4DX_CAPTURE_START` | number | 600 | First recorded frame | With `M4DX_CAPTURE` | #176, 2026-12-05 |
| `M4DX_CAPTURE_FRAMES` | number | 60 | How many | With `M4DX_CAPTURE` | #176, 2026-12-05 |
| `M4DX_CAPTURE_TRIGGER` | file | not set | Recording starts once this file exists | With `M4DX_CAPTURE` | #176, 2026-12-05 |
| `M4DX_CAPTURE_FRAME` | number | not set | Saves this one frame as a picture |  | #21, 2026-12-04 |
| `M4DX_DUMP_TEXTURES` | folder | not set | Also saves all textures of one size | With `M4DX_CAPTURE_FRAME` | #26, 2026-12-04 |
| `M4DX_DUMP_SIZE` | WxH | size of the picture | That size | With `M4DX_DUMP_TEXTURES` | #26, 2026-12-04 |
| `M4DX_DUMP_REFLECTION` | 0, 1 | 0 | Prints what the shader converter reports |  | #17, 2026-12-04 |
| `M4DX_SHADER_DUMP` | existing folder | not set | Saves the game's shaders | Don't share them | #26, 2026-12-04 |
| `M4DX_SO_GS_DUMP` | 0, 1 | 0 | Prints geometry shaders changed for stream output | Don't share them | #146, 2026-12-05 |
| `M4DX_SHADER_REPLACE` | folder | not set | Uses shaders from this folder instead | Changes the picture | #26, 2026-12-04 |
| `M4DX_TYPED_PAD_DUMP` | existing folder | not set | Saves shaders before and after M4DX's corrections | Don't share them | #142, 2026-12-05 |
| `M4DX_MSC_DUMP` | folder | not set | Saves converted shaders and lists of them | Don't share them | #252, 2026-12-07 |
| `M4DX_SKIP_SHADERS` | hashes, comma-separated | not set | Leaves out draws and dispatches with these shaders | Changes the picture | #26, 2026-12-04 |
| `M4DX_NULL_PS` | 1, or hashes | 0 | Empties pixel shaders | Changes the picture | #54, 2026-12-04 |
| `M4DX_OCCLUSION_VISIBLE` | 0, 1 | 0 | Every occlusion query says "visible" | To check for objects that vanish | #140, 2026-12-04 |
| `M4DX_QOPS_CAP` | number | 1024 | Occlusion queries per pass | To test the limits | #320, 2026-12-16 |
| `M4DX_VIS_SLOTS` | 16 to 32768 | 1024 | Query slots per pass | To test the limits | #320, 2026-12-16 |
| `M4DX_DISCARD_FORCE_LOAD` | 0, 1 | 0 | Keeps the loads that `M4DX_DISCARD` would skip | To narrow down a fault | #211, 2026-12-06 |
| `M4DX_DISCARD_NO_DEFER` | 0, 1 | 0 | Always stores render targets | To narrow down a fault | #211, 2026-12-06 |
| `M4DX_DIAG_UMA` | 1, 0 | 1 | 0 reports a GPU with memory of its own | Changes how the game behaves | #281, 2026-12-08 |
| `M4DX_DIAG_BUDGET_MUL` | number | 1 | Multiplies the reported memory budget | As above | #281, 2026-12-08 |
| `M4DX_DIAG_TS_FREQ_MUL` | number | 1 | Multiplies the reported timestamp clock | As above | #281, 2026-12-08 |
| `M4DX_DIAG_NO_ALIAS` | 0, 1 | 0 | Resources never share memory | Needs much more memory | #281, 2026-12-08 |
| `M4DX_DIAG_STALL_FILE` | Windows path | not set | One pause as soon as this file exists | To provoke a hitch | #281, 2026-12-08 |
| `M4DX_DIAG_STALL_MS` | milliseconds | 3000 | Length of that pause | With `M4DX_DIAG_STALL_FILE` | #281, 2026-12-08 |
| `M4DX_ALLOW_MIXED_BUILDS` | 0, 1 | 0 | Lets the Windows and macOS halves come from different builds | Development only; can crash | #183, 2026-12-05 |
| `M4DX_STEREO_LOG` | 0, 1 | 0 | 3D log |  | #276, 2026-12-07 |
| `M4DX_STEREO_DEBUG` | 0, 1, 5, 8 | 0 | Shows shift, menu mask or snapshots instead of the picture |  | #275, 2026-12-07 |
| `M4DX_STEREO_TRACE` | number | not set | Logs the passes of every n-th frame |  | #273, 2026-12-07 |
| `M4DX_STEREO_TRACE_PATH` | path prefix | /tmp/m4dx-stereo-trace | Where to | With `M4DX_STEREO_TRACE` | #273, 2026-12-07 |
| `M4DX_STEREO_PASSES` | frame number | not set | Lists one frame's passes (`sbs`) |  | #276, 2026-12-07 |
| `M4DX_STEREO_PASSES_PATH` | file | /tmp/m4dx-stereo-passes.txt | Where to | With `M4DX_STEREO_PASSES` | #276, 2026-12-07 |
| `M4DX_STEREO_CUT_FRAMES` | n, or n@start | 0 | One log line per frame on how the scene was found | Starts at frame 2000 unless given | #325, 2026-12-19 |
| `M4DX_STEREO_CUT_DUMP` | frame number, log | 0 | Logs everything in that frame | For new games | #323, 2026-12-18 |
| `M4DX_STEREO_NEAR_DUMP` | folder | not set | Saves the data the near-plane search read |  | #316, 2026-12-13 |
| `M4DX_STEREO_PREV_WHY` | any value | not set | Logs why motion vectors weren't corrected | Read by the shader converter library | #325, 2026-12-19 |
| `M4DX_STEREO_COMPARE` | frame number | not set | Saves both ways of making 3D for comparison (`sbs`) |  | #295, 2026-12-09 |
| `M4DX_STEREO_COMPARE_COUNT` | number | 1 | How many frames | With `M4DX_STEREO_COMPARE` | #325, 2026-12-19 |
| `M4DX_STEREO_COMPARE_EVERY` | number | 1 | Every n-th frame | With `M4DX_STEREO_COMPARE` | #325, 2026-12-19 |
| `M4DX_STEREO_COMPARE_TRIGGER` | file | not set | Starts once this file exists | With `M4DX_STEREO_COMPARE` | #325, 2026-12-19 |
| `M4DX_STEREO_COMPARE_TWINS` | 0, 1 | 0 | Also saves the textures of both eyes | With `M4DX_STEREO_COMPARE` | #325, 2026-12-19 |
| `M4DX_STEREO_COMPARE_MAX_MB` | MB | 4096 | Memory limit | With `M4DX_STEREO_COMPARE` | #345, 2026-12-25 |
| `M4DX_STEREO_COMPARE_PATH` | path prefix | /tmp/m4dx-stereo-compare | Where to | With `M4DX_STEREO_COMPARE` | #295, 2026-12-09 |

</details>

<details>
<summary><b>Paths and libraries</b> (8)</summary>

| Flag | Values | Default | What it does | When to use it, or the risk | Added |
|---|---|---|---|---|---|
| `M4DX_MSC_PATH` | file or folder | searched for | Apple's Metal Shader Converter. Searched for in `~/Developer/toolchains/msc-4.0b3`, then `/usr/local/lib` | Set it if yours is elsewhere. No fallback if it can't be loaded | #5, 2026-12-04 |
| `M4DX_MSC_PRE4` | 0, 1 | detected | Treats the converter as older than 4.0 | Only if the detection is wrong | #252, 2026-12-07 |
| `M4DX_DXILCONV_PATH` | file or folder | searched for | Converter for older shaders (`libdxilconv.dylib`). Searched for beside M4DX's library, then in `~/Developer/toolchains` | For testing another build | #22, 2026-12-04 |
| `M4DX_DXC_PATH` | file or folder | searched for | Microsoft's shader compiler (`libdxcompiler.dylib`). Searched for in `~/Developer/toolchains` | Used for some geometry and stream-output work | #68, 2026-12-04 |
| `M4DX_SHADER_CACHE` | folder, 0 | on | Where converted shaders are kept (`~/Library/Caches/M4DX/msc`) | 0 converts them again at every start: long loading | #75, 2026-12-04 |
| `M4DX_CACHE_ID` | content, path | content | How the shader cache tells converters apart. `content`: a new copy of the same converter keeps the cache | `path`, as before #353, converts every shader again after each new build | #374, 2026-12-25 |
| `M4DX_CACHE_LEGACY` | files, separated by `:` | none | Other copies of the same converters, such as an older build's, whose shaders from before #353 are taken over | Only with `M4DX_CACHE_ID=content` | #353, 2026-12-25 |
| `M4DX_RT_COMPRESS_PROFILE` | file | one per game | What `M4DX_RT_COMPRESS` has learned (`~/Library/Caches/M4DX/rtc`) | For comparisons | #292, 2026-12-08 |
| `M4DX_RT_COMPRESS_ONLY` | format:WxH, ... | not set | Limits `M4DX_RT_COMPRESS` to these textures | To narrow down a fault | #338, 2026-12-23 |
| `M4DX_CAPTURE_PATH` | file | /tmp/m4dx-capture.bmp | Picture from `M4DX_CAPTURE_FRAME` |  | #21, 2026-12-04 |

</details>

<details>
<summary><b>Old flags with no use left</b> (20)</summary>

M4DX still reads them, but they are only there for comparison with older versions. The value in brackets is the default.

- `M4DX_BIND_DIET` (0): leaves out repeated bindings; no gain measured
- `M4DX_CONT_ANY` (0): an older barrier rule
- `M4DX_COPY_NARROW` (0): narrower waits for copies; no gain measured
- `M4DX_DISCARD_STORE` (0): also skips stores; can leave old contents behind
- `M4DX_DISPATCH_OVERLAP` (0): fewer barriers between dispatches; no gain measured
- `M4DX_ENCODE_AT_SUBMIT` (0): translates lists on the game's thread; the old way
- `M4DX_FENCE_THREAD_PER_WAIT` (0): one thread per fence wait; the old way
- `M4DX_LAYER_COMMIT` (0): flushes window changes; not needed
- `M4DX_PARALLEL_ENCODE` (0): one thread per command list; an old way
- `M4DX_PRESENT_ASYNC` (0): an earlier version of `M4DX_PRESENT_QUEUE`
- `M4DX_PSO_DEFER` (0): compiles pipelines in the background; moved the hitch to the first draw
- `M4DX_PSO_DEFER_THREADS` (16): threads for it
- `M4DX_PSO_MAXCONC` (0): asks Metal for more compile processes; no change measured
- `M4DX_PSO_STAGES` (0): keeps converted shaders in memory; too little gain
- `M4DX_QOPS` (parallel): `serial` adds up queries the old, slow way
- `M4DX_QUEUE_CHUNK_US` (0): sends work after a time instead of a count; no gain
- `M4DX_SIGNAL_FLUSH` (0): an extra full wait before a fence signal; an experiment
- `M4DX_TS_RESOLVE` (not set): `now` or `0`: older name for `M4DX_TS_MODE=now`
- `M4DX_UAV_FULL` (0): UAV barriers as full barriers; the old way
- `M4DX_UAV_RESOURCE` (0): UAV barriers per resource; no gain, and needs `M4DX_UAV_TRACK=1`

</details>

## For developers

A pull request that adds, changes or removes a flag also changes its row here. Check with:

```sh
python3 tools/check-flags.py
```

It fails if M4DX reads a flag that this page lacks, or if this page names one that M4DX no longer reads. It doesn't check defaults or descriptions.
