<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# HZD `ridegrass`: per-pass GPU time on the Windows PC (ground truth for the perf plan)

**Machine:** Windows 11 Pro 26100, AMD Radeon RX 6700 XT, native D3D12 (no M4DX). Replay = PIX export-to-cpp of
`ridegrass.wpix` (riding + combat, 1920x1200 native, no FSR), timing-patched (`PIXREPLAY_TIMING`: EndQuery timestamps
around every draw/dispatch, 100 MHz, AMD end-of-pipe, so `end - begin` ≈ incremental GPU time). 40 replayed frames, all
at the same clock state (median **17.83 ms** of draw/dispatch time per frame); per-entry value = median over the frames.

`pc-rx6700xt-ridegrass-perpass.csv`: one row per entry of passmap's D3D12 stream (HZD-silicon `tools/passmap.py`,
`tools/perpass_compare.py` `stream()`), with the same indexing the Mac per-encoder comparison uses:
`type` R = render pass (same RTV set + DSV, no other GPU event in between), C = run of dispatches / UAV clears,
B = copies (not timed: 0); `first_gid` = PIX GlobalId; `n_timed` = draws/dispatches; `atts` = (RTV resource ids), DSV id;
`top_shaders` = PS (R) or CS (C) fnv64 × count.

Totals: 199 R = 14.1 ms, 23 C = 3.29 ms, 14 B. Heaviest entries: the two depth-only passes on DSV 5887 at gid 267/361
(~1.0 ms each, ~95 draws), compute run at gid 2656 (0.73 ms), the 5-RT G-buffer passes at gid 763/862/1004 (~0.65 ms
each), the deferred sun-light pass b5b3e24d (gid 2632, 0.66 ms), compute 6979044d (gid 1733, 0.63 ms).

Caveats: per-draw timestamps add a little overhead and serialize back-to-back draws; copies and clears aren't timed;
this is the AMD's cost profile, which differs from Apple's (see HZD-silicon perframe/README.md). Use it to rank and to
match passes, not as an absolute target.

## Per-frame API counts (same capture)

`pc-rx6700xt-ridegrass-frame.csv`: what HZD itself asks D3D12 for in one `ridegrass` frame, counted from the PIX
export-to-cpp (`CommandLists_*.cpp`, `RenderFrameWorker_000.cpp`; Windows 11 Pro 26100, RX 6700 XT, native D3D12).
For comparing the replay's encoder/pass/barrier/commit structure with the app's own: 168 RT/DSV bindings, 26 clears,
37 discards, 300 `ResourceBarrier` calls (1020 entries: 772 transition, 188 UAV, 60 aliasing), no `BeginRenderPass`,
2390 draws, 86 dispatches, 16 single-query timestamp resolves; 14 `ExecuteCommandLists` (graphics 10 calls / 70 lists,
async compute 4 / 1 each), 20 signals, 1 cross-queue wait, 1 present. Per pass in the CSV above: 199 R, 23 C, 14 B.

## DiscardResource (same capture)

`pc-rx6700xt-ridegrass-discards.csv`: the 37 `DiscardResource` calls of one frame (all whole-resource, `nullptr` region),
each mapped onto the pass stream of `pc-rx6700xt-ridegrass-perpass.csv`: `discard_before_pass` (the pass index right
after the discard), the next and previous pass that attach the resource as RTV/DSV, and whether that next pass clears it.
- 36 of 37 are discards of a target *before its first attach in the frame* (none was attached earlier in the frame:
  transient/aliased targets). 12 of those first attaches clear anyway; *24 attach without a clear*, so M4DX's
  Load there reads contents the app declared undefined. Distance from discard to that attach: 0–41 passes.
- So the useful mapping is _load_ = DontCare on the first attach after a discard (not _store_ = DontCare on an earlier pass).
  Exact rule for the unix side: mark the texture discarded on DiscardResource, clear the mark on any write (clear,
  copy, UAV write, resolve, being stored as an attachment), and begin a pass with loadAction DontCare for any
  attachment still marked. `DiscardResource` doesn't cross the wire today, so it needs an op.
