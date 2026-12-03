# What HZD's "empty" encoders contain (task b, 2026-12-04)

Question from PLAN §0 / cost_model "Q-hzd": with every shader nulled, D3DMetal's HZD frame still took 17.4 ms on the M2 Pro,
and some single encoders took 0.5–1.4 ms. What's in them: formats, sizes, sample count, load/store, coverage?

**Short answer.** They are **single-draw full-screen colour passes at 1920x1200** (lighting/IBL, SSR/composite, tonemap),
not the G-buffer or shadow maps. One RGBA16F target (sometimes 2, sometimes + D32S8), sample count 1 everywhere, Load/Store on
every attachment, coverage 1.0. Their "empty" time correlates strongly with the cost of their **real** pixel shaders on
the PC (Spearman ρ = 0.78 over 62 full-screen passes), and passes with an identical signature differ 5× (0.21–1.12 ms).
**So these shaders were most likely not nulled in the "all-null" run.** The 17.4 ms "structural cost" is overstated, and so
probably is PLAN §0's "0.2 ms per empty pass under D3DMetal".

## Sources and method

- **Mac**: the labelled all-null Metal System Traces of 2026-12-03 (HZD-silicon `hzprof` shim with `HZPROF_LABEL=1`, M2 Pro,
  macOS 27.0.1, CrossOver 26 / D3DMetal 3.0, 1920x1200 native, sfstereo SBS output). Two runs: `an` (21:11, 189 frames) and
  `an2` (22:46, 137 frames, after the library dump was extended to 10,542 libs). They agree within 1–2 % on every row below.
  Kept at `~/Developer/HZD-silicon/traces/allnull-2026-12-03/` on Gioele's Mac (not in git).
- **PC**: the Windows worker's PIX analysis of the same scene at native resolution (`HZD-pcshaders/pc-shaders/perframe/`:
  `canyonnat_underfill.csv` = per-pass draws, primitives, PS invocations, coverage, depth/stencil, PC ms; `canyonnat_fixed_cost.json` =
  per-attachment format, load and store).
- **Tools** (new, `tools/trace/`): `gpi2csv.py` (xctrace GPU-interval XML → CSV), `gpienc.py` (one row per encoder;
  frames anchored on the `R0 256x256 f115 n1 o0` encoder), `enckeys.py` (per-key medians across frames), `passmap.py` (joins Mac keys
  `WxH f<MTLPixelFormat> n<RTs>[d][s] o<ordinal>` to D3D12 passes). A key joins (`ok`) when the signature has the same number of passes
  on both sides. 78 keys join; 100 rows don't, mostly because D3DMetal merges passes (G-buffer 18 → 4, 240x150 / 480x300 chains), and
  11 are Mac-only.
- Times are median busy µs per encoder per frame on the trace's Vertex / Fragment channels. "Fragment span" (first start to last end)
  equals busy for all rows below: no gaps inside the encoders.

## The all-null frame, by category (an2, per frame)

~200 encoders per frame: 159 render, 25 compute, 17 blit. Frame span 18.4 ms.

| Category | encoders/frame | vertex ms | fragment ms | compute ms |
|---|---|---|---|---|
| Full-res colour passes (mostly 1-draw full-screen) | 28 | 0.38 | **7.52** | — |
| Compute + blit | 42 | — | — | 3.61 |
| Reduced-res colour (960x600 and below, 256², 600x590) | 104 | 1.51 | 2.30 | 0.07 |
| SBS 3840x1200 composite (sfstereo, Mac-only) | 3 | 0.03 | 1.34 | — |
| Shadow / depth-only (3072², 2048², 1024²) | 17 | 0.62 | 0.87 | — |
| G-buffer (5 RT + D32S8) | 4 | 0.37 | 0.86 | — |
| Depth prepass | 3 | 0.14 | 0.03 | — |

## The 20 most expensive "empty" encoders

Attachments are listed with load/store from the D3D12 side; D3DMetal's actual Metal load/store actions aren't in the trace.
No pass uses MSAA (sample count 1 everywhere, PC capture).

| Mac key | D3D12 pass, first PS | join | vtx µs | frag µs | draws | coverage | attachments (load/store) | PC real ms |
|---|---|---|---|---|---|---|---|---|
| 1920x1200 f115 n2ds o1 | P99 49ecf11b | ok | 9 | **1402** | 1 | 1.0 | RGBA16F·load/store RG16F·load/store D32S8·load/store | 0.449 |
| 1920x1200 f115 n1 o3 | P98 30f42dfa | ok | 10 | **1115** | 1 | 1.0 | RGBA16F·load/store | 0.6588 |
| 3840x1200 f90 n1 o1 | Mac-only  | mac_only | 10 | **1082** | — | — | — | — |
| 1920x1200 f71 n5ds o1 | P8 6d15e2b9 | count_mismatch | 275 | **730** | 108 | 0.195 | RGBA8_SRGB·load/store RGBA16F·load/store RG16·load/store RGBA16F·load/store RGBA8·load/store D32S8·load/store | 0.4762 |
| 1920x1200 f115 n1 o1 | P96 d81cb62a | ok | 10 | **597** | 1 | 1.0 | RGBA16F·discard/store | 0.2125 |
| 1920x1200 f90 n2 o0 | P154 92831b78 | ok | 9 | **593** | 1 | 1.0 | RGB10A2·load/store R8·load/store | 0.2214 |
| 1920x1200 f90 n1 o1 | P164 048555f9 | count_mismatch | 36 | **532** | 1 | 1.0 | RGB10A2·load/store | 0.1843 |
| 1920x1200 f115 n2ds o6 | P112 d168ee36 | ok | 13 | **514** | 8 | 0.14 | RGBA16F·load/store RG16F·load/store D32S8·load/store | 0.055 |
| 1920x1200 f65 n1 o0 | Mac-only  | mac_only | 7 | **477** | — | — | — | — |
| 1920x1200 f115 n2 o0 | P106 bbe87d1a | ok | 8 | **437** | 1 | 1.0 | RGBA16F·discard/store RGBA16F·load/store | 0.1874 |
| 1920x1200 f115 n1 o0 | P95 75f8cdc0 | ok | 10 | **313** | 1 | 1.0 | RGBA16F·load/store | 0.0896 |
| 1920x1200 f115 n2 o1 | P114 b8dc3a9c | ok | 8 | **308** | 1 | 1.0 | RGBA16F·load/store R16F·discard/store | 0.1122 |
| 1920x1200 f115 n1 o2 | P97 e0fcd9a3 | ok | 10 | **215** | 1 | 1.0 | RGBA16F·load/store | 0.0849 |
| 480x300 f115 n1d o0 | P27 baf0707a | ok | 18 | **200** | 1 | 1.0 | RGBA16F·load/store D32·load/store | 0.0349 |
| 960x600 f115 n2 o0 | P113 fa807d69 | ok | 6 | **189** | 1 | 1.0 | RGBA16F·load/store RGBA16F·load/store | 0.0575 |
| 1920x1200 f115 n1ds o0 | P1 57d85d50 | ok | 13 | **166** | 3 | 3.0 | RGBA16F·clear/store D32S8·clear/store | 0.4484 |
| 1920x1200 f90 n1 o0 | P163 6f6959e7 | count_mismatch | 32 | **156** | 1 | 1.0 | RGB10A2·load/store | 0.1297 |
| 3072x3072 f-252 n0d o1 | P52 b0933a79 | count_mismatch | 78 | **137** | 153 | 0.154 | D32·load/store | 0.245 |
| 960x600 f115 n1 o3 | P80 a9149e61 | count_mismatch | 12 | **133** | 1 | 1.0 | RGBA16F·discard/store | 0.0488 |
| 3072x3072 f-252 n0d o2 | P56 b0933a79 | count_mismatch | 71 | **115** | 141 | 0.013 | D32·load/store | 0.1745 |

Notes:
- Coverage = PS invocations / RT pixels (1.0 = the draw covers the target once).
- The G-buffer rows are D3DMetal-merged encoders (`count_mismatch`: 18 D3D12 passes, 4 Mac encoders). The PC columns show the first pass of the
  same ordinal only.
- `3840x1200 f90 n1` is sfstereo's side-by-side composite (both eyes), which has no D3D12 pass.

## Why the time looks like real shading, not structure

1. **Same signature, 5× spread.** Six passes share `1920x1200 f115 n1` (one RGBA16F target, one full-screen draw, coverage 1.0): their
   null-frame costs are 0.21 (`e0fcd9a3`, a trivial copy), 0.31 (`75f8cdc0`), 0.60 (`d81cb62a`) and 1.12 ms (`30f42dfa`). With empty pixel
   shaders, identical targets and identical geometry should cost the same.
2. **They track the real shader cost.** Over the 62 joined single-draw full-screen passes, the Mac all-null time vs the PC's real
   per-pass time gives Spearman ρ = 0.78. The ratio clusters at 2.3–3.5× for the expensive ones, roughly the Mac/PC ratio for real shading.
3. **Some passes clearly were nulled**: `515652e2` (960x600 RG16F; PC 0.36 ms) costs 0.09 ms, and `441920f0` costs 0.002 ms vs 0.019 on the PC.
   Coverage was partial, not zero.
4. **Nothing else runs during them.** Overlap with any other GPU interval during these encoders is ~0 µs (compute, other fragment and
   vertex work). They aren't stalled behind concurrent work: whatever runs is the encoder's own fragment work.
5. **Native reference (M2 Pro, encbench hot):** an empty or 1-draw pass costs 11–14 µs; a full-screen Load/Store pass costs ~30 µs
   (1 RT + depth) to ~110 µs (4×RGBA16F + depth), with compressible content.

**Most likely explanation:** the library swap (`hzprof` replaces `newLibraryWithData:` results by fnv64 of the bytes) didn't reach these
pipelines. Candidates: D3DMetal built them from a path the hook doesn't see (an on-disk pipeline/binary-archive cache, or functions
linked into the pipeline, such as the stage-in/visible functions already suspected for the vertex stage), or they were compiled before
the dump existed. The notes from that night already record that "vertex nulling does not stop geometry". This now looks like it also
affected part of the fragment stage.

**Check (needs the game; not run tonight):** in the all-null state, log per render encoder which pipelines were bound and whether each
pipeline's fragment library came from `repl/`. That is a `setRenderPipelineState:` → library fnv map; note that D3DMetal's binds are invisible
to ObjC swizzling, so map it at pipeline creation instead. Alternatively, Xcode GPU-capture one all-null frame and read P99's fragment function.

## Consequences for M4DX

- **Don't use the 17.4 ms all-null frame, or "0.2 ms per empty pass under D3DMetal", as the structural-cost baseline.** Keep it out of
  the goal-setting in PLAN §1 until the check above is done. Re-measure with our own layer's null-shader mode (PLAN §3.9), where coverage is ours.
- What the trace still supports:
  - The G-buffer's 4 D3DMetal encoders cost 0.86 ms fragment + 0.37 ms vertex in total. The synthetic B7 says 22 lists as one
    suspended/resumed pass save ~0.9 ms on the M2 Pro against 22 encoders. D3DMetal already merges down to 4, so the merge gain left in HZD's
    G-buffer is about 3 splits × ~110 µs ≈ 0.3 ms (matches the worker's estimate).
  - Shadow maps (17 encoders, 0.87 ms fragment): per-map regrouping saves ~10 splits × ~25–35 µs ≈ 0.3 ms on the M2 Pro.
  - Full-res single-draw passes are mostly *different* targets, so the planner can't merge them. What it can do: load/store inference
    (DontCare where the pass overwrites everything; HZD's 1-draw passes cover 1.0) and fewer barriers.
- So the merge-side payoff on HZD is ~0.5–1 ms on the M2 Pro, not several ms. The rest of the gap to D3DMetal has to come from
  sync (P5), binding/shader work (P7) and per-draw CPU/GPU overhead, which these traces can't separate.
