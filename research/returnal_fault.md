<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Returnal's GPU page faults and hangs: what is ruled out (25-26 Dec 2026)

**The cause is not found.** This page exists so that nobody repeats the work. Machine: **M2 Pro, 16-core GPU, macOS 27.2.1**, game under Rosetta. Results are from 25 Dec unless a date is given.

## What happens

Rarely, while a level loads or play begins, the GPU reads an address that isn't there, or stops making progress. 27 launches that day:

| Converter cache | Launches | Page faults | Hangs |
|---|---|---|---|
| Empty (about 7,000 shaders converted) | 20 | 2 | 1 |
| Filled | 7 | 0 | 0 |

- 3 of 20 fits anything from 3 to 38 %. **It doesn't show that an empty cache matters:** all three landing there happens by luck in 39 % of cases. Hangs have also come with a filled cache (2 in 55 launches).
- A clean series proves little: about 19 clean launches in a row are needed for 95 % at this rate.

## What the records show [measured, with our memory history and the kernel log]

- **One page fault** stops in the fragment stage of a small bloom pass (57x37), or in one of the two passes after it. The other failed in the same command list, without marks for the pass.
- **The hang** stops in a batch of two plain clears of new textures: no shader, no descriptor, no barrier, no wait.
- The faulting addresses were 0, 0xCAF00 and 0xDAF28800. Nothing of ours lies there.
- All three page-fault reports name the same GPU unit. In Asahi Linux's reverse-engineered table that is the unit that fetches the tiler's output for the fragment stage, not the one for shader reads. Those names aren't Apple's.
- At all three stops no other recorded work of the game was running on the GPU.

## Ruled out

| Suspect | Evidence | How firm |
|---|---|---|
| Shader conversion damages memory | all 6,434 dumped shaders converted under guard malloc and AddressSanitizer: 0 errors | firm for our converter |
| New or half-made pipelines | the failed commits used pipelines at least 15 s old, or none at all; Metal compiled none | firm for these three |
| Command allocators or upload memory reused too early | 11,257 resets and 9,148 reuses checked in one failing run: 0 broken | firm for what is recorded |
| Resources freed too early | 0 broken in 2,108 and 2,816 releases | firm for what is recorded |
| A wrong root address of ours | every root address of a failed commit was checked | firm for that commit |
| Queue Waits that end early (#367) | 0 of 14,060 in the hang's record | firm for that hang |
| Work overlapping at that moment | nothing else ran at the three stops | firm for "at that moment", not for earlier damage |
| Clears of new targets on their own queue | none near the two page faults; the hang's textures have memory of their own | firm |
| The frame's own content | a recorded play frame was replayed about 45 times without an error | weak: frames never overlap there, and it isn't loading |
| The bloom list by itself, in a Metal bench | 105,880 and 42,976 commits, no error; the rebuilt version of 26 Dec, with real pass sizes, freed heaps and archives loaded beside it, 32,991 commits, no error | at the game's rough rate of 1 in 7,000 about 5 faults would be expected in the last one |

## Still open, best first

1. What Metal keeps between the vertex and the fragment stage is damaged or gone when the fragment stage reads it. It fits the unit and the addresses, but doesn't explain the hang. The last bench speaks against it.
2. Heaps freed and made again while commits wait. Seen 3.5 ms before one of the faults, not near the other.
3. An earlier stray write that shows in the next simple pass. The only candidate that explains both kinds. Nothing points to a writer.
4. The hang as a fault of its own.
5. Metal or the driver.

Descriptors and constants have **never been recorded in a failing launch**.

## Next steps that would decide something

- Replay a recorded frame with Metal's shader validation and look for writes outside a buffer. Weak if clean, because loading isn't in the recording.
- Replay with overlapping frames (`m4dx-replay --overlap`, on a local branch; tried on Hellblade only).
- Not useful: more launches of the game without a change that is being tested.
