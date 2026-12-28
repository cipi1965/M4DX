<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# The halo of simulated 3D: causes, and what does not cure it (25 Dec 2026)

`M4DX_STEREO=reproject` makes the second eye by shifting the picture ([stereo.md](stereo.md)). Beside near objects a strip opens that the first eye never saw. Today it is filled with a copy of the background next to it, which shows as a halo.
Machine: **M2 Pro, 16-core GPU, macOS 27.2.1**, offline on captured pairs with a real right eye for comparison. Strip error = mean difference to the real right eye inside the strips, 0-255. **[M]** unless marked.
Limits fixed beforehand: at least 30 % less strip error in two games, no more flicker, under 0.5 ms.

## Short answer

- **One frame doesn't hold the hidden background.** The best mix of 14 colours from the same frame, trained on other frames, gains only 5-13 % in Hellblade and HZD. No fill from a single frame will reach 30 %.
- **11-22 % of the strip area in Hellblade and HZD isn't hidden at all.** Behind a thin branch or post the first eye does show the background on the object's other side. Using it is cheap and correct, but not enough by itself.
- **A memory of 8 earlier frames** reaches 30-48 % in moving scenes and nothing when the camera is almost still.
- **Rendering the strips for real costs almost as much as a second eye.**

## Where the error comes from

| Clip | Strips, % of the eye | Strip error | Background past a thin object | Near object in the copy | 2 px at the border | Invented background |
|---|---|---|---|---|---|---|
| Hellblade, nearly still | 1.46 | 15.7 | 13 % | 10 % | 10 % | 67 % |
| Hellblade, walking | 1.52 | 17.2 | 16 % | 11 % | 10 % | 63 % |
| HZD, turning | 5.33 | 24.8 | 24 % | 13 % | 19 % | 43 % |
| HZD, walking | 2.62 | 21.3 | 23 % | 16 % | 22 % | 38 % |
| Satisfactory, walking | 1.41 | 23.2 | 12 % | 47 % | 38 % | 2 % |

Scaling the shift differently gains nothing. Things without depth and the HUD make about 1 % of the error. Satisfactory's strips are 1-4 pixels wide beside grass, a weak test.

## What was tried

| Idea | Strip error | Cost | Verdict |
|---|---|---|---|
| Background past thin objects, from this frame | -9 to -14 %, Satisfactory -3 % | -0.03 to +0.08 ms | correct and cheap, under the limit; prototype, not on main. Hellblade's flicker falls from 3.82 to 2.50 JND, as with perfect strips |
| Copy starts further out, brightness matched at the seam | +3 to +19 % | - | worse, dropped |
| Memory of 8 frames, moved by a fitted camera, on top of the first | HZD -48 and -33 %, Hellblade walking -31 %, still -10 %, Satisfactory -5 % | not measured; 0.3-0.5 ms and 110 MB [G] | prototype. Can do harm when the picture changes from blurred to sharp |
| The same, used only where the background beside the strip matches | HZD -47 and -36 %, Hellblade -30 % | as above | cures that harm; not finished |
| 23 frames instead of 8 | no gain | - | dropped |
| Half-size real right eye, strips only | 15.6 -> 2.7 Hellblade, 24.8 -> 2.8 HZD, 18.7 -> 10.4 Satisfactory | **3.9 / 9.0 / 8.9 ms** | don't build |
| Split shift, both eyes by half (exists) | strips half as wide | about 3 % fps in HZD | in use |

- **Why the half-size eye is so dear:** geometry, targets, full-screen passes and compute cost nearly the same however few pixels are drawn. A full second eye costs 10.8 ms (Hellblade), 20.9 (HZD), 21.4 (Satisfactory megabase).
- No fill finds what was never visible: beside a followed character with a still camera nothing helps.

## Real 3D: a fixed cost of its own

Two real eyes cost 1.2-3.7 ms per frame before anything is drawn for the second one. Most of it is **copying whole descriptor heaps**: 3.1 of 3.7 ms in the megabase, 2.7 of 3.0 in Satisfactory's first save, 0.7 of 1.2 in Hellblade, 0.4 of 1.3 in HZD.
Copying only what changed saved 2.7 ms (first save), 3.1 (megabase) and 0.7 (Hellblade) in replays. **It isn't safe yet:** one check showed slightly wrong right-eye pixels (0.01 %), not reproduced in five runs, so the fix made for it is unproven. Never run in a game.

## Open

- A real source of camera motion for the memory (the matrices the stereo code finds, or DLSS motion vectors), then its cost and flicker.
- A second copy direction for what stays hidden behind thin objects: both sides are known there.
- The HUD with the thin-object change was never tested live.
