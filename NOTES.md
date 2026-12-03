# NOTES: state and findings

## 2026-12-03: Phase 0 started

**Machine for this repo: Apple M5 Max (40-core GPU), 64 GB, macOS 27.2.1, SDK 27.2, Metal 4 supported.**
This is *not* the machine PLAN.md was written on (M2 Pro, with `~/Developer/HZD-silicon`, `HZD-pcshaders` and their measurements). Those repos and tools are not on this Mac. CrossOver is installed here (with a Steam bottle); no meson, no mingw yet (`brew install meson mingw-w64` will be needed for P1).

### Done
- Repo created (`git init`, nothing committed yet). PLAN.md copied in (the reviewed version from ~/Downloads).
- `bench/encbench.m`: Metal 4 microbenchmarks B1, B2, B3, B7. Results in `bench/results/`, analysis in `research/cost_model.md`.
- Research done: `research/metal4.md`, `research/licenses.md` (Q0), `research/dxmt.md`, and `research/decisions.md` (Q0–Q6, pending the user's OK on the license and the loading method).
- PLAN.md merged with the friend's newer revision (`~/Downloads/PLAN (1).md`: D3DMetal ~0.2 ms vs native ~0.03 ms per empty pass on the M2 Pro).
- References cloned read-only: `~/Developer/_ref/dxmt`, `~/Developer/_ref/vkd3d-proton`.
- **CrossOver 26.3's Wine is x86_64-only**: the layer's unix side runs under Rosetta (see decisions.md).

### Key finding so far
On the M5 Max, the per-render-encoder fixed cost is **5–8 µs**, not the 0.5–1.4 ms measured for "empty" encoders in HZD on the M2 Pro. Splitting a full-screen pass costs 16–47 µs at 1920x1200; a fence chain adds 7–12 µs per boundary; suspend/resume is free. For a ~216-encoder frame that is 3.5–10 ms of boundary cost: worth attacking, but it doesn't explain HZD's 17.3 ms all-null frame. See `research/cost_model.md`, "Open questions".

### Next
- Run `bench/encbench all` on the M2 Pro to check whether the GPU generation explains the difference.
- Find out what HZD's ~1 ms encoders contain (capture on the M2 Pro).
- ~~Correctness test for Fragment→Vertex barriers~~ Done (`bench/fvbarrier.m`): **not honoured inside a render encoder.** A PS→VS dependency forces an encoder split.
- B4 (binding), B5 (residency), B6 (pipeline creation) are not written yet.

## 2026-12-04: M2 Pro benchmarks (Gioele's session)
- `bench/encbench all` on the M2 Pro (macOS 27.0.1): cold and `--heat 2` runs in `bench/results/m2pro-*`. Analysis: `research/cost_model.md`, "M2 Pro".
- **New `--heat MS` option**: cold samples let DVFS drop the GPU clock and inflate small costs 2–3× on the M2 Pro. Use `--heat 2` for every new run (the M5 Max table should be redone hot).
- M2 Pro hot: 11–14 µs per empty encoder; full-screen split 30 µs (1 RT+D) to 110 µs (4×RGBA16F+D32); fence chain +2–7 µs. On older GPUs merging (P6) is worth more per boundary than sync (P5).
