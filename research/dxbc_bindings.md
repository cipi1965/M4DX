<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# M4DX_DXBC_BINDINGS: SM 4/5.0 bindings from declarations when RDEF is stripped (2026-12-12)

Default `2` since 2026-12-12 (`0` = off, main's old behaviour), after the M2 Pro live A/B of #310 itself (below). Code: `dxbc_scan::bindings` (one private declaration walk, `scan_decls`),
`sig::class_bindings_rdef_decl`, `sig::dxbc_decl_bindings`, `RootSig::srv_uav_use(.., decl)` and its two callers
in pipeline.rs, the profile file name in `rtc::profile_path`.

## Problem

Unreal Engine 4 cooks its SM 5.0 shaders with the reflection stripped: Hellblade and Returnal ship DXBC containers
with signatures and a `SHEX` part only, no `RDEF` (and no PSV0, no DXIL). Two features read a shader's bindings from
RDEF for SM 4/5 bytecode, and without it count the shader as reading every resource:

- **M4DX_RT_COMPRESS** (default on Apple8/9): its feedback check (does a draw's pixel shader sample a texture it
  renders into?) flags every RT+UAV candidate a UE4 pixel shader draws into, so they stay uncompressed (and keep
  ShaderWrite + PixelFormatView). hb1: 6 of 8 candidates flagged, all for unresolved bindings.
- **M4DX_RR_NARROW** (default on): the vertex-side wait of an RT->SRV transition is deferred to the draws whose
  vertex-side stages may read the resource. Every UE4 vertex shader counts as "any", so every deferred wait is taken.

SM 4.0-5.0 bytecode declares each constant buffer, sampler, SRV and UAV it uses, one register per declaration
(`dcl_constant_buffer`, `dcl_sampler`, `dcl_resource*`, `dcl_unordered_access_view*`; no resource arrays or
ranges, no register spaces, no descriptor-heap indexing). The declarations are the shader's whole binding set: an
exact stand-in for RDEF.

## What the flag does

| value | RT_COMPRESS feedback check (pixel shader) | RR_NARROW (VS/HS/DS/GS) | RT_COMPRESS default profile |
|---|---|---|---|
| 0 | RDEF or "any" (the old behaviour) | RDEF or "any" (the old behaviour) | `~/Library/Caches/M4DX/rtc/<exe>.txt` |
| 1 | RDEF, else declarations | as main | `<exe>.decl.txt` |
| 2 (default; also unset or anything else) | RDEF, else declarations | RDEF, else declarations | `<exe>.decl.txt` |

`dxbc_scan::bindings` returns None, which the callers take as "reads anything" exactly as without the flag, for:
DXIL or PSV0 containers, SM 5.1 or later, class linkage (`interface_call`, `dcl_function_body`,
`dcl_function_table`, `dcl_interface`: a resource may be indexed through an interface's data), a declaration whose
operand type doesn't match the opcode, isn't a 1-D immediate register (constant buffers: 2-D, register and
size), or whose index lies outside the instruction, and a token stream that doesn't walk to its declared end.
`M4DX_DXBC_SCAN=0` turns it off too. With an RDEF part, RDEF wins.

## RT_COMPRESS profiles (caveat)

RT_COMPRESS's feedback bits are sticky: a texture marked once is never compressed again. A profile learned
without the flag marks nearly every UE4 candidate as a feedback target (hb1: 6 of 8), so turning the flag on
with the same profile changes nothing for those textures. Two ways out were considered:

- a **profile version bump** (v2 header; a v1 file's feedback entries forgotten, together with their "seen" bit
  so they are relearned uncompressed rather than compressed blind). It also throws away the bits of games that
  don't need the flag, and a v2 profile read with the flag off would again hold bits learned under the other rule.
- a **per-mode profile file** (chosen): with `M4DX_DXBC_BINDINGS` >= 1 the default profile is `<exe>.decl.txt`.
  Each mode only ever reads bits learned under its own rule; flipping the default later starts a fresh profile
  (its first session only learns: no texture is compressed in it), and turning the flag off again goes back to the
  old file, whose bits are still right for that mode. No format change.

An explicit `M4DX_RT_COMPRESS_PROFILE` is used as given: live A/B arms need one file per mode (as before).

## Data

M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3; replays with `M4DX_TEX_USAGE_NARROW=1 --dealias-rt`, Apple8
RT_COMPRESS state emulated with `M4DX_RT_COMPRESS=2` and a profile learned per arm in a first session.

- Static scan of every DXBC container in the captures (`tools/replay/shexscan.py --strict`, a port of `scan_decls`):
  hb1 378 distinct, all stripped SM 4/5.0, **378 read**; ret1 6,426 distinct (6,425 stripped SM 4/5.0, 1 DXIL),
  **6,425 read**. No SM 5.1, no class linkage, nothing refused.
- hb1 RT_COMPRESS: feedback targets 6 -> **0** (8 candidates, 1 real UAV user); uncompressed colour attachment
  traffic **194.0 -> 0.8 MB/frame** (texfmt census, Apple8 rule), the RG11B10F scene colour (9 passes/frame)
  among them.
- hb1 RR_NARROW (`=2`): passlog `V` (vertex-side resolution of deferred waits, 60 frames) 1,950 any -> 180 hit /
  35,891 miss; deferred Fragment->Vertex waits `v` **34 -> 7 per frame** (median, frames 5-59).
- ret1: feedback targets 14 -> **0** (18 candidates, 4 real UAV users kept); uncompressed colour attachment traffic
  **163.1 -> 49.9 MB/frame** (the rest is an RG11B10F scene colour that really is a UAV); `V` 3,059 any -> 420 hit /
  82,934 miss; `v` **52 -> 15 per frame**.
- Images, hb1: byte-identical (60/60 PNGs) `=2` vs unset, in the default state and in the RT_COMPRESS state (each
  arm with its own learned profile), and the `=2` RT_COMPRESS run vs the unset default run.
- Images, ret1: its replay isn't deterministic (GPU particle sim allocating with atomics), not even in frames 0-1
  (max |d| 2-4 between two runs of the same build, 0 pixels off by more than 8). Every pair, `=2` vs unset in both
  states and unset vs unset / `=2` vs `=2`: frames 0-1 max |d| 2-4 and 0.0000 % off by more than 8; frames 2-59
  mean 0.22-0.30 % and worst 0.63-0.72 % for `=2` vs unset, against 0.34-0.38 % / 0.81-0.96 % for the same-flag
  controls.

Live (M2 Pro 16-core GPU, macOS 27.0.1, CrossOver 26.3; Hellblade untraced, build main + #307 + #308): `=2`
-0.43 ms GPU (11.49 -> 11.06 ms), +3.6 % fps, every run better than every baseline run; `=1` -0.10 ms.

## Tests

- `cargo test dxbc`: `dxbc_bindings_stripped` (an FXC-shaped stripped vs_5_0: signatures + SHEX, every declaration
  kind, an instruction with an extended opcode token; SHDR; RDEF wins; a shader with no SRV is "none", not
  unknown), `dxbc_bindings_malformed` (each malformed declaration or stream -> None -> "any").
- `rrnarrowtest ... dxbc` / `dxbc-gs`: rrnarrowtest's 7 scenarios with every shader compiled at run time as SM 5.0
  DXBC and stripped (D3DStripShader; Wine's d3dcompiler_47 is vkd3d-shader based, parts `ISGN OSGN SHDR`), the
  Fragment->Vertex read of the just-rendered texture in the VS or in an emulated GS. With `=2` the passlog shows the
  DXIL run's pattern (30 hit / 51 miss), with `=0` 42 any; all scenarios pass both ways.
- `rtcfeedbacktest decl|any`: a stripped ps_5_0 that samples its own render target's texture through an SRV must be
  a feedback target with and without the flag; with it, a draw that samples another texture must not be.

## Live A/B of #310 itself (M2 Pro 16-core GPU, Apple8, macOS 27.0.1, CrossOver 26.3; build 27ada8f, main + #307 + #308; untraced; B = off, X = `2`)

- Hellblade (hb6, run-20261212-032442, B X X B X B, default profiles): B 11.75 ms HUD GPU (11.79, 11.71, 11.76), 16.43 Mcycles/frame,
  84.6 fps; X 11.14 ms (10.60, 11.13, 11.20), 15.49 Mcycles/frame, 87.7 fps: **-0.61 ms (-5.2 %), -5.7 % cycles, +3.7 % fps**;
  every X run faster than every B run (s02-X was disturbed by mouse input; without it X is 11.17 ms). RT_COMPRESS: the
  `<exe>.decl.txt` profile learned 0 feedback targets, `<exe>.txt` 8.
- Returnal (ret4, run-20261212-034031, B X X B X B): B 19.38 ms (19.38, 19.34, 19.41), 52.4 fps; X 18.69 ms (18.70, 18.69,
  18.50), 53.9 fps: **-0.69 ms (-3.6 %), +2.9 % fps**; every X run faster than every B run.
- HZD (live10, wt-combo, run-20261212-021140): neutral (21.31 vs 21.26 ms), popcheck 4/4 minor, 0 major.
- vkd3d-proton with `=2`: 565/599 (564 on main), no regressions. run-tests 95/95 with the default (`2`) and with `=0`.
