# Phase 0 decisions (Q0–Q6), 2026-12-03

Inputs: `licenses.md`, `dxmt.md`, `metal4.md`, `cost_model.md`. Status: decided by the user on 2026-12-03 where marked **DECIDED**; the rest are recommendations.

**User direction (2026-12-03):** a direct D3D12 → Metal 4 translation layer, **no Vulkan anywhere**. No contributions to DXMT or vkd3d-proton (we may still borrow LGPL code with attribution).

## Q0. Licensing gate: no hard blocker
- **Metal Shader Converter:** the dylib may be redistributed unmodified "for the sole purpose of shader conversion" (§2.B), Apple hardware only, no reverse engineering. The text was read from a third-party copy of MSC 4.0 beta 3, **not from Apple's installer: re-check §2.B in the installer of the version we ship.** → Re-checked 2026-12-03 from Apple's 3.0 and 4.0b3 installers: confirmed. Until then, load a user-installed MSC; nothing else depends on bundling it. The runtime header is Apache-2.0.
- **DXMT and airconv:** LGPL-2.1-or-later since 2026-04-25 (MIT up to v0.80).
- **vkd3d-proton (core and tests):** LGPL-2.1+. Its tests can be built for Windows and load whichever `d3d12.dll` they find.
- **GPTK/D3DMetal:** evaluation only; no redistribution and no reverse engineering. Never use the `libdxilconv` / `libmetalirconverter` copies bundled with D3DMetal.
- **Upstream policy:** DXMT forbids AI-generated contributions; vkd3d-proton wants only humans contacting upstream. We can reuse their code but not upstream to them.
- **Project license: LGPL-3.0-or-later. DECIDED** (2026-12-04, by Matteo; was LGPL-2.1-or-later). Reason: Apache-2.0 code (MSC's `metal_irconverter_runtime.h`, for GS/tessellation emulation) is compatible with LGPLv3, not v2.1. Borrowed LGPL-2.1-or-later code (DXMT, vkd3d) stays usable under its "or later" clause.
- **Shader converter: Metal Shader Converter. DECIDED.** Bundle it if §2.B of Apple's installer license allows; otherwise users download and install MSC themselves and the layer finds it at a known path.

## Q1. Base: fresh repo, borrowing DXMT's Wine plumbing. **DECIDED** (fresh repo; no upstream contributions)
DXMT already has a D3D12 front end (~11.9k lines, off by default, Metal 3). It ignores `ResourceBarrier` and chains every encoder through one shared fence, which is exactly the behaviour we measured as expensive. Its backend is what we'd replace, so a fork would mostly be deletion. **Copy its Wine unixlib bridge, `macdrv_functions` window hookup and build setup, with attribution.** Also study its D3D11 pass merging and hazard tracking as a reference for the planner.

## Q2. Metal 4 features for milestone 1 (from `metal4.md`)
Needed: MTL4 queue, allocator and command buffer, render and compute encoders, argument tables, residency sets (plus `CAMetalLayer.residencySet`), `MTLSharedEvent`, drawable wait/signal, legacy pipeline-state creation. Can wait: `MTL4Compiler` async plus archives (P7), suspend/resume (P6), sparse mappings, ML encoders, mesh shaders, ray tracing.
Hard limits that shape the design:
- an argument table holds 31 buffers, 128 textures and 16 samplers, so descriptor tables go through argument buffers;
- at most 32 residency sets per queue;
- no `setVertexBuffer` or `setBytes`, and index buffers are passed per draw;
- no tessellation on the MTL4 render encoder, and no typed UAV or texture clears (compute fallback needed);
- `MTLTextureViewPool` suits SRV/UAV descriptors well (1M views worked).

## Q3. Binding model: MSC's top-level argument buffer first
Start with MSC's convention: the top-level argument buffer is bound by address through the argument table. Whether MSC 4.0 has Metal 4 helpers is **unverified** until MSC is installed. Compacted per-pipeline layouts stay in P7. Benchmark B4 is not written yet; do it before P2's binding code is final.

## Q4. Shader path (**DECIDED**: MSC)
- **Default:** DXIL → MSC → metallib, loaded with `newLibraryWithData:` (`MTL4LibraryDescriptor` only takes MSL source).
- **DXBC:** Microsoft's dxilconv, built from source (NCSA license), then MSC.
- **airconv:** optional fallback only. It handles 123 of 273 DXIL opcodes and is pinned to LLVM 15.

## Q5. Shader cache key
Key = hash(DXIL) + root-signature layout hash + MSC version + converter flags + layer version.
- Converted metallibs go to a per-bottle disk cache.
- Per-render-target-format variants use pipeline specialization (`Unspecialized` formats plus `newRenderPipelineStateBySpecializationWithDescriptor:pipeline:`), so one library serves every target format.
- Producing MSC output ahead of time from a game's shader blobs is possible but not planned for v1.

## Q6. Loading into CrossOver without modifying CrossOver.app

**Answered by experiment (2026-12-03, CrossOver 26.3 = Wine 11.0, bottle `m4dx-test`):**
- CrossOver's `wine` script **overwrites `WINEDLLPATH`**, so option 1 doesn't work through it.
- Since Wine 9, `find_builtin_without_file` only searches the DLL path while a prefix is being created. In normal runs **a builtin must also exist as a file in the bottle's system32**. ntdll then loads the real builtin and its unix library from `WINEDLLPATH`.
- **Working method:** copy our builtin DLLs into the test bottle's system32 (`tools/install-bottle.sh`) and launch with CrossOver's own `wineloader` under the environment its script would set, plus our `out/` dir on `WINEDLLPATH` (`tools/run-in-bottle.sh`). Nothing inside CrossOver.app changes.
- Verified: `bridgeprobe.exe` → `m4dxbridge.dll` → Wine unix call → Rust `m4dxbridge.so` (x86_64 under Rosetta) → `Apple M5 Max, metal4=1`.
- Open: launching games from the CrossOver UI (its script resets `WINEDLLPATH`). Options: install the .so next to CrossOver's own unix libs in a *cloned* CrossOver app, or a bottle-level hook. Decide at P4.

Original options considered:
In order of preference, testing each in a **throwaway bottle** first:
1. A per-bottle `WINEDLLPATH` pointing at our builtin DLLs, with a uniquely named bridge so it can't collide with CrossOver's DXMT. Whether CrossOver keeps a user-set `WINEDLLPATH` is **unverified**.
2. Native PE DLLs in the bottle plus per-exe registry DllOverrides.
3. A cloned CrossOver app (only with the user's OK).

## Languages and toolchain. **DECIDED** (2026-12-03)
- **Native (unix) side: Rust.** Metal 4 via `objc2-metal` 0.3.2, which binds all 31 `MTL4*.h` headers. Probe verified on this Mac: MTL4 queue, allocator, command buffer and encoder created from Rust built for **aarch64-apple-darwin and x86_64-apple-darwin** (the latter under Rosetta, as in CrossOver).
  - Built as a `cdylib` exporting Wine's `__wine_unix_call_funcs` table (`extern "C" fn(*mut c_void) -> NTSTATUS`). `panic = "abort"`: no unwinding across the Wine boundary.
  - Metal Shader Converter is loaded at runtime (`libloading`) from the user's install path, so a missing MSC gives a clear error instead of a load failure.
- **PE side (`d3d12.dll`, `dxgi.dll`): C++ with llvm-mingw.** It's COM-heavy and can reuse Wine/DXMT headers; Rust COM vtables would cost more than they give. Targets x86_64 now, ARM64EC later.
- **Shared wire format** (unix-call parameter structs and the recorded command IR): one C header is the source of truth; Rust bindings are generated from it with `bindgen`, so the two sides can't drift.
- **Build:** meson drives the PE side and calls `cargo` for the native side.
- **Installed (2026-12-03):** meson 1.12.1 (Homebrew), Rust 1.100 with targets aarch64 + x86_64-apple-darwin, llvm-mingw 20261202 (universal) in `~/Developer/toolchains/` (`source tools/env.sh`). x86_64 and ARM64EC test DLLs built.
- **Metal Shader Converter: 4.0 beta 3 (`metal-irconverter` 4.0.3). DECIDED.** It is the only version with Metal 4 runtime helpers (`IR_RUNTIME_METAL4`: `MTL4RenderCommandEncoder` / `MTL4ArgumentTable` in `metal_irconverter_runtime.h`). 3.0 is kept as a fallback. Both are extracted (not installed) from Apple-signed pkgs into `~/Developer/toolchains/msc-4.0b3` and `msc-3.0`; universal x86_64 + arm64 dylibs.
- **MSC license, verified from Apple's installer (both 3.0 and 4.0b3):** §2.B grants a license to "install, use, test, and distribute the Dynamic Libraries for the sole purpose of shader conversion". **Bundling `libmetalirconverter.dylib` is allowed**, unmodified and for shader conversion only. Apple hardware only (§2.D), no reverse engineering (§2.E). `metal_irconverter_runtime.h` is Apache-2.0. The headers and CLI tool fall under §2.A (internal development use).

## Target platforms: CrossOver 26 (x86_64/Rosetta) first, ARM64 Wine later. **DECIDED** (2026-12-03)
Start on CrossOver's x86_64 Wine; move to ARM64 Wine (11.23+) later. Rules from day one, so the move is cheap:
1. Windows toolchain: **llvm-mingw** (builds x86_64 and ARM64EC), not GCC mingw.
2. PE↔unix call parameter structs use **fixed-size types only** (pointers as `UINT64`), no architecture-dependent layout.
3. No x86-specific code in the core (no SSE intrinsics or inline asm, except behind a portable wrapper).
4. The unix side **also compiles for arm64** from the start, even before it runs there.
5. CrossOver-specific code (the `macdrv_functions` window/CAMetalLayer hookup) lives behind **one small interface**: upstream Wine 11.23's winemac may differ.
6. CPU timings measured under Rosetta are provisional: re-measure on ARM64 Wine. GPU numbers carry over.

### Background on ARM64 Wine
- **Wine 11.23** (development release, 27 Nov 2026) added a **native ARM64 macOS build**. x86/x86-64 Windows code is emulated inside Wine by FEX via **ARM64EC**, not by Rosetta. CodeWeavers ships this in a CrossOver Preview. Sources: [heise](https://www.heise.de/en/news/Wine-for-Mac-adds-native-ARM64-support-on-macOS-11545090.html), [wine-devel](https://list.winehq.org/hyperkitty/list/wine-devel@list.winehq.org/thread/CKG5CEN2BE5VRXZ7O7NX4YUSBH3247WH/), [bytewider](https://bytewider.com/news/wine-11-23-arm64-macos/).
- With it, our **unix side is native arm64**, and our **PE DLLs can be ARM64EC**, so recording and planning run natively inside the emulated x64 game process.
- Caveats (UNVERIFIED, check in P1):
  - reports conflict on whether macOS 26.5 or macOS 27 is required (this Mac has 27.2.1);
  - native mode reportedly needs a restricted entitlement, a development certificate and a provisioning profile;
  - FEX vs Rosetta game performance is unproven;
  - Rosetta 2 is reportedly mostly gone after macOS 28, which makes ARM64 Wine the long-term path anyway.
- **Build matrix:** unix side arm64 + x86_64; PE side ARM64EC + x86_64 (ARM64EC needs llvm-mingw). Same source.

## Finding: no native arm64 side under CrossOver 26.3
CrossOver 26.3's Wine is **x86_64 only** (`lib/wine/x86_64-unix/*.so`, `wineserver` are x86_64; checked on this machine). So the "unix side" is an **x86_64 dylib under Rosetta**, not native arm64. The Metal framework itself still runs natively (Rosetta forwards system framework calls).
Consequences:
- PLAN §3's diagram ("libd3d12metal, arm64 native") is wrong for CrossOver. The whole layer's CPU code (recording and planner) runs translated, as D3DMetal's does. This gives us no disadvantage relative to D3DMetal, but the CPU budget (PLAN §3.2, < 50 ns per command) must be measured under Rosetta.
- The PE/unix split still matters for Wine's ABI and to keep Metal/ObjC out of PE code. "Fewer crossings" now saves Wine syscall-thunk cost rather than x86/arm transitions.
- Option for later, only if CPU-bound: an out-of-process native arm64 helper fed through shared memory. Complex; not in v1.
- The licensing agent confirmed with an x86_64 scratch probe that the MTL4 queue, allocator, command buffer, argument table and compiler all work from an x86_64 process.

## Cost-model consequence (from `cost_model.md` plus the M2 Pro numbers in PLAN §0)
- Native Metal pass cost is small: 5–8 µs fixed on the M5 Max; ~30 µs for an empty full-resolution pass on the M2 Pro.
- D3DMetal's ~0.2 ms per pass is therefore mostly serialization and waits.
- **P5 (hazard tracker plus minimal sync) is the first big lever. P6 merging is second**, worth roughly 16–47 µs per merged full-screen split on the M5 Max.
- Suspend/resume is free, so keep it for parallel-recorded passes.
- A PS→VS dependency inside a pass forces an encoder split (Fragment→Vertex barriers are not honoured inside a render encoder).
