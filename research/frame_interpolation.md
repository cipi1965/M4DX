<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Frame interpolation on the M2 Pro: a prototype works, not on main (25 Dec 2026)

Question: can M4DX show a made picture between two real ones, for games without their own frame generation, at an acceptable GPU cost?
Interpolated frames never count towards the 60 fps goal, and this would be off by default.
Machine for every number: **M2 Pro, 16-core GPU (Apple8), macOS 27.2.1**, 1814x1178, built-in 120 Hz screen. **[M]** measured, **[D]** derived, **[G]** guess. The code is on local branches and not published.

## Short answer

- **Metal's interpolator is too dear here: 5.73 ms per picture** (limit fixed beforehand: 3.0). It works on Apple8 (`supportsDevice` and `supportsMetal4FX` are both 1).
- **A warp of our own costs 0.56 ms** and is as good on moderate motion. Not for fast turns at a low frame rate.
- **First live run** (Satisfactory megabase, one launch of 45 s per arm): 47.7 -> 45.2 real, **90.4 shown per second**, latency 23.9 -> 42.9 ms, no GPU error. The pace rule was missed by 0.7 ms, and nobody has judged the moving picture.
- It only makes sense between about 30 and 60 real fps on a 120 Hz screen.

## Cost [M]

GPU kept busy, clock 1,384-1,396 MHz:

| | ms |
|---|---|
| Metal's interpolator, 1814x1178 | 5.73 |
| the same, depth and motion at half size | 4.98 |
| the same, everything at half size | 1.48 |
| own warp, full size | **0.56** |
| own warp, with the HUD composited | 0.62 |
| own warp, depth and motion at half size | 0.35 |

Metal's interpolator takes 120-210 ms to create the first time per format (464 ms once in a live path): create it off the game's thread.

## What the interpolator wants [M or from the header]

- `motionTexture` times `motionVectorScale` = pixels, x right, y down, pointing to where the pixel **was**. Checked with a moving square: right sign error 0.21, wrong sign 1.3, repeated frame 1.98.
- `deltaTime` in seconds; field of view vertical, in degrees; `depthReversed` defaults to YES.
- `shouldResetHistory` exists, although Apple's guide says there is no reset property. The first two pictures after a reset are no better than a repeat.
- It makes only the picture half-way in time.
- **The HUD must be out of the picture.** With it inside, bars vanish or land 200 pixels away. With the picture before the HUD as colour and `uiTextureComposited`, the HUD is right.
- Now and then it hands back exactly the newest frame.

## Quality [M, offline]

Frame n+1 made from n and n+2, so twice the normal step; error 0-255 where the picture moves:

| | Repeat | Blend | Metal | Own warp |
|---|---|---|---|---|
| HZD, walking | 26.4 | 22.5 | 12.0 | 56 % below repeat, 48 % below blend |
| Satisfactory, slow | 21.3 | 18.5 | 8.8 | 8.8 |
| Satisfactory, large steps | 28.2 | 23.8 | 19.1 | not good enough |

The motion here was an estimate or had its sky repaired by hand. Known faults: thin moving parts (arms, hair, grass) break up, made pictures are softer (0.82 of the sharpness), HUD labels run half a step ahead, and brightness changes between two frames flicker.

## Finding the inputs without help from the game

Depth, the picture before the HUD and motion can be found generically:

- **Motion candidates:** a colour target of the depth's size with two 16/32-bit channels, or four drawn together with that depth. 56 readings are tried (offset, plain or signed square, scale, signs).
- **Proof on the GPU:** warp the last picture with each reading at about 60,000 places and compare. A reading counts only if it beats "not moving" and every different reading by a margin, in five frames.
- **Proven in Hellblade and Satisfactory**; HZD's vectors pass too, but no picture without its HUD was found. No wrong candidate passed in any capture. Encodings differ: Hellblade is linear around the middle, Satisfactory a signed square, HZD plain float with the camera included.
- Pixels without a vector need the camera: matrix pairs from the depth pass's constants, tested the same way.
- **Cost** in steady state: GPU 0.34-0.45 ms, CPU 0.13-0.44 ms per frame. Targets were 0.3 each; the GPU target was missed.
- Open fault: after standing still a slightly wrong camera pair (0.2-0.3 pixels off) can win.

## Through the games' own interfaces

| Game | Own frame generation |
|---|---|
| Satisfactory | NVIDIA, AMD and Intel |
| Returnal | NVIDIA only, through a Streamline version whose interface was never published |
| HZD, Hellblade, Artisan | none; in HZD and Hellblade the DLSS bridge already receives depth, motion and jitter |

AMD's FidelityFX interface is public (MIT), has five functions and no hardware check in its headers. A DLL of ours that answers it received valid inputs in 600 of 600 frames per report in Satisfactory: depth, motion, camera, jitter and a picture without the HUD.
Sign and scale of the motion are right on paper, not yet proven by pictures. NVIDIA's path refuses without its driver, NVAPI and Reflex.

## Presenting two pictures per frame [M]

- Order: copy, interpolation and a signal go on the game's own queue right behind the frame; the present thread shows the middle picture at once and the real one half an interval later with `presentAtTime`.
- With a steady test source at 40, 45 and 50 fps: every pair right, nothing out of order, pace error 2.06-2.44 ms, 11-16 ms more latency. A source that is 0.7-0.9 ms uneven already missed the 3 ms limit at 45 and 50 fps.
- A picture appears on the first 8.33 ms step at least about 8 ms after its time and about 16.5 ms after it was handed over (window, 120 Hz). M4DX has to learn both while running.
- Live, most of the pace error is the game's own (9.75 ms before anything is added).
- A guard should switch it off below 30 real fps (Apple's advice for its interpolator) or when the game keeps less than 75 % of its own frames.

## Open

Moving pictures judged by eye; Hellblade's quality score; the GPU cost of the finder; HDR; screens with another refresh rate; sessions longer than 45 s. Don't combine it with `M4DX_RT_COMPRESS_SELF=1` as it is: the motion copy can read the wrong one of the two textures [by reading].
