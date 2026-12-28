<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Horizon Zero Dawn: three possible limits of the native frame (28 Dec 2026)

Three questions about the GPU frame at native resolution: the full stop between two ExecuteCommandLists calls, the big full-screen shaders, and vertex time per shader pair.
**None of them gives a gain worth building.** Machine: M2 Pro, 16-core GPU, macOS 27.2.1; replay of one recorded scene, 1814x1178, main b1952fb with the five sync switches on. **[M]** measured, **[D]** derived.

## 1. The full stop between two calls: at most 0.24 ms, closed

Every command's reads and writes in five frames, by memory range, each call against all calls since the last stop that has to stay (anything unresolved would count as touching everything; nothing was unresolved) [D]:

| Queue | Calls a frame | Stops where nothing overlaps |
|---|---|---|
| main | 7 | 2, between small calls of 1 to 6 dispatches |
| copy | 6 | 5, one texture upload each |
| async compute | 2 | 0 (a queue wait before each) |

- The one stop between two big calls (G-buffer, then everything after it) is needed: the next pass reads a depth copy made just before it. The GPU idles there for 0.7 us, plus 3.5 us for the barrier's encoder [M, 33 frames].
- What could run side by side there is one 135 us compute encoder. All upper limits together: 0.24 ms; without exact tracking of about 1,600 draws' descriptors 0.05-0.1 ms [D].
- No stop was left out for this. [lost_waits.md](lost_waits.md) shows what goes wrong without them.
- Limits: whole textures instead of subresources; overlap from one frame to the next is derived, as the replay idles between frames.

## 2. What limits the four big full-screen shaders: reads and arithmetic, closed
`xctrace` gives no limiter counters here: the counter tables stay empty with the Metal System Trace template, also with the Metal GPU Counters instrument added. So a sensitivity test: the same shader with
extra work whose result is added with weight 1e-30 (control flow unchanged), one replay trace per version, 15-18 frames, fragment time in us, 10th percentile [M]:

| Shader | unchanged | every texture read twice, same place | second read elsewhere in the texture | 256 more multiply-adds a pixel |
|---|---|---|---|---|
| `49ecf11b` environment light | 1225 | +190 (16 %) | +343 (28 %) | **+386 (32 %)** |
| `b5b3e24d` sun and shadow | 1011 | **+735 (73 %)** | +680 | +174 (17 %) |
| `30f42dfa` ambient, 907x907 | 573 | **+402 (70 %)** | +366 | +62 (11 %) |
| `92831b78` post composite | 499 | +188 (38 %) | +219 (44 %) | +235 (47 %) |
| `e680778e` (not changed, control) | 430 | 419 | 417 | 422 |

A second trace of the unchanged version ran at a lower GPU clock (control 479); scaled by the control it gives 1223, 1005, 581 and 512.

Reading [D]:
- **Sun and ambient: the number of texture reads.** Doubling them costs about 70 %, and reads elsewhere cost no more than reads in the same place, so cache misses aren't the limit.
- **Environment light: arithmetic.** Texture reads are a small part; it is the only one where reads elsewhere clearly cost more (0.15 ms).
- **Post composite: mixed**, arithmetic and reads, plus the known 0.18 ms of texture fences (#365).
- Buffer reads weren't varied. The versions with direct Metal code and the same descriptor tables were as fast as the converter's, so the binding form isn't a limit there.

Can the translation layer relieve it with the same picture? **Nothing found.** Texture layout, swizzle and compression act on memory traffic, which isn't what limits the sun and ambient shaders. The number of reads and
the arithmetic are the game's. Another format or lower precision changes the picture. What stays is #365.

Limits: one trace per version, one scene; extra work also changes register use, so the percentages rank the causes, they don't split the time. The pictures of these versions weren't compared.
## 3. First use of a shader program: not the cause, closed

Guess: vertex time follows the number of shader pairs (about 7 us each) because a program's first use fetches its code and constants. `bench/firstuse.m`: 100 different vertex programs, 300 vertices a draw, 40 repetitions, random order [M]:

| vertex program | extra per program, used once | used five times in a row | round robin, per change |
|---|---|---|---|
| small (2 rounds) | 0.02 us | 0 | 0.02 us |
| 24 rounds | 0.09 us | 0.20 us | 0.06 us |
| 96 rounds (about 800 multiply-adds, all constants different) | **0.21 us** | 0.60 us | 0.15 us |
- Same vertex program in 100 pipelines: 0.01 us per change. Pixel programs used once: 0-0.05 us each.
- **Refuted for code and in-code constants:** 0.2-0.6 us, not 7. 99 pairs would be 0.02-0.06 ms, not 0.7. No prefetching, sorting or code sharing is worth building. CLOSED.
- **The 7 us were a correlation.** Vertex time of the 13 passes or pass groups with more than 10 draws (trace of 25 Dec, counts from the same capture frame) against one count at a time, R2: pipelines 0.975, **instances 0.979**, vertex shaders 0.946, buffers 0.940, draws 0.88, indices 0.81. The two big groups (prepass, G-buffer) decide it.
  Among the ten shadow passes alone, pipelines give only 0.69 (5.5 us each), indices 0.78, both together 0.86. So the number of pairs isn't shown to be the cause; passes with many pairs also have more instances, meshes and buffers [D].
- Not tested: programs that read real descriptor tables, textures and vertex buffers nobody touched before (first touch of a mesh's memory). That cost belongs to the mesh, not to the pipeline, and a translation layer can't avoid the read.

