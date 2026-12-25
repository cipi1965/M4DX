# Fuzz test for the synchronisation; M4DX_SYNC_CHAIN and M4DX_PASS_WAR (opt-in)

Builds on #356 (`copy-tail`), merge that first.

**What it adds**
- `sync_fuzz_order`: 3000 random valid D3D12 programs, encoded without running them. It checks from the recorded Metal barriers that every two
  commands touching the same memory are ordered. About 1 s, runs with `cargo test`. Failing programs are reduced and printed.
- `sync_fuzz_gpu` and `sync_fuzz_in_pass` (`--ignored`): the same idea by contents, on the GPU.
- Two opt-in fixes for what it found. With every switch off the encoding of the 3000 programs is the same as main's (compared by a digest).

**What it found** (programs of 3000 with a missing order)

| | |
|---|---|
| main 6aa486a | 353 |
| `M4DX_COPY_TAIL=1` | 101 |
| and `M4DX_SYNC_CHAIN=1`, `M4DX_PASS_WAR=1`, `M4DX_INPASS_SPLIT=1` | 0 (and 0 of 168,000 more) |

1. A draw writes a UAV and a later draw of the same pass reads it at another pixel: the in-pass barrier has no effect on an M2 Pro. 300 of 300 runs
   wrong, 0 of 300 with the existing `M4DX_INPASS_SPLIT=1`. The M5 Max had given correct results (research/inpass_split.md).
2. A pass continued from the previous list writes as a UAV what an earlier draw of it read: 50 of 50 runs wrong for each of four reduced programs.
   Fix: `M4DX_PASS_WAR=1` ends the pass.
3. Two transitions of a resource with no work in between lose the first one's wait. Fix: `M4DX_SYNC_CHAIN=1`. Found offline only.

GPU numbers: M2 Pro 16-core, macOS 27.2.1. Minimal cases, and what the test doesn't cover: research/sync_fuzz.md.

**Before any of this becomes a default**
- No game was run and the GPU cost isn't measured. `M4DX_PASS_WAR` and `M4DX_INPASS_SPLIT` add render passes where they apply.
- The GPU test ran out of GPU memory once through a mistake of its own (fixed, checked offline). It needs one more GPU run, also with main's settings.
- `cargo test` now runs with the four switches on, so it no longer tests the shipped default; the `copy_tail_*` tests fail with `M4DX_COPY_TAIL=0` as intended.
