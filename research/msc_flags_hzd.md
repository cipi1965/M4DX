<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# MSC compatibility flags: what they cost on HZD's heaviest shaders

**Question** (perf plan, M2 Pro finding: HZD fragment work ≈ 16 ms/frame vs D3DMetal's whole frame at 14.6 ms): how much
of that could MSC's codegen options explain?

**Method** (Windows PC, MSC 4.0b3 for Windows, offline): the 25 heaviest PS/CS of the HZD `ridegrass` frame, ranked by
native RX 6700 XT GPU time (`bench/results/pc-rx6700xt-ridegrass-perpass.csv`, #69), each converted from its DXIL
blob under six flag sets: ours (`msc.rs` `compat_flags()`: boundsCheck + textureMinLODClamp + samplerLODBias +
disableNanInfOptimization), ours minus each flag, and none. The AIR bitcode in each metallib was parsed with LLVM
(llvmlite) and its instructions counted. 23 of 25 converted under every variant (2 need options the CLI run didn't give).

**Results** (instruction count relative to ours):

| variant | unweighted | weighted by PC time |
|---|---|---|
| − boundsCheck | −0.9% | −3.2% |
| − textureMinLODClamp | −1.3% | −2.4% |
| − samplerLODBias | −1.0% | −2.5% |
| − disableNanInfOptimization | 0.0% | 0.0% |
| none | −3.1% | **−8.2%** |

- The big shaders barely change: the deferred sun light (b5b3e24d, 2473 instr) −1.7% with no flags, the ambient/IV
  lighting 30f42dfa (6442) −0.2%, 49ecf11b (4220) −0.4%. G-buffer materials (38d54f36, a6550db6, 3d579c94, e1106c49,
  ce79fe28) −4…−6%.
- Small shaders pay the most in relative terms: the depth-prepass/alpha-test PS (d730212a and five siblings, 67 instr)
  −19%, small CSs (a48e4b2e, 45806dd5) −14%. Those are dominated by per-sample overhead anyway.
- boundsCheck adds compare+select pairs (e.g. b5b3e24d: 246 vs 114 select+icmp); LOD clamp/bias add sampler-argument
  math. `disableNanInfOptimization` changes nothing at the AIR level (it may still change backend fast-math; not
  measurable here).

**Conclusion:** dropping every flag would trim roughly 8% of time-weighted AIR. That's worth doing per shader where
D3D12 allows it (perf plan F), but it can't explain fragment ≈ 16 ms vs D3DMetal's 14.6 ms whole frame. Look first at
pass structure (load/store actions, tile memory, render-pass count) and at backend-level differences (register
pressure/occupancy of MSC output vs D3DMetal's), which an AIR count can't see.

**Caveat:** AIR is pre-backend LLVM; Apple's GPU compiler may fold or expand these differently, so this ranks the flags,
it doesn't time them. A per-flag timing on the M2 Pro (`M4DX_MSC_FLAGS=<mask>` with the MSC cache cleared) would settle it.
