# Q0: Licensing gate

Researched 2026-12-03. This is not legal advice. **UNVERIFIED** marks anything not read from an authoritative text.

Reference clones (read-only, `git clone --depth 1`):
- `~/Developer/_ref/dxmt` @ `0060b56` (2026-12-03)
- `~/Developer/_ref/vkd3d-proton` @ `0959f0e` (2026-12-03)

## TL;DR

| Component | License | Can our open-source layer ship it or reuse it? |
|---|---|---|
| Metal Shader Converter `libmetalirconverter.dylib` | Apple proprietary ("Software License Agreement for Metal Shader Converter") | **Yes, unmodified, for shader conversion only.** §2.B grants a right to "install, use, test, and **distribute** the Dynamic Libraries for the sole purpose of shader conversion". Apple hardware only; no reverse engineering. |
| MSC headers (`metal_irconverter.h`, `metal_irconverter_runtime.h`) | Apache-2.0 (Apple) | Yes. Keep the notice. Apache-2.0 code can only be combined with LGPL **v3** (see the recommendation). |
| DXMT (current `main`, and every release after v0.80) | **LGPL-2.1-or-later** (changed 2026-04-25) | Forking: yes, and the fork stays LGPL. Copying its bridge into our project: yes, if our project is LGPL-2.1+ (or GPL). Not into MIT/Apache code. |
| DXMT ≤ v0.80 (tag of 2026-04-23) | MIT | Snapshot code can be taken under MIT (it has no D3D12 or DXIL support). |
| DXMT `airconv` | Same as DXMT (LGPL-2.1+, per-file headers "Copyright 2026 Feifan He for CodeWeavers") | Same as DXMT |
| vkd3d-proton (core and `tests/`) | LGPL-2.1-or-later | Running the tests: no obligations. Shipping modified test sources or binaries: LGPL source obligations. Don't copy core code into a non-LGPL project. |
| Wine vkd3d | LGPL-2.1-or-later | Reference; same rules as vkd3d-proton |
| dxil-spirv | MIT | Free to reuse |
| DirectXShaderCompiler / dxilconv | University of Illinois/NCSA (LLVM release license) | Free to build and ship with attribution. Build it ourselves; never take Apple's copy from D3DMetal. |
| SPIRV-Cross | Apache-2.0 | Free to reuse (same Apache/LGPL-2.1 caveat) |
| GPTK / D3DMetal | Apple proprietary ("Software License Agreement for Game Porting Toolkit") | Never redistribute, disassemble, decompile or modify it. Black-box use for evaluation only. |

**No hard blocker.** The default shader path (DXIL → MSC → metallib) is legally shippable. Originally recommended: LGPL-2.1-or-later, the same as DXMT, vkd3d-proton and Wine. **Update 2026-12-04: the project is LGPL-3.0-or-later** (Matteo's decision), so Apache-2.0 code (MSC's runtime header) can be combined; the LGPL-2.1-or-later code we borrow stays usable through its "or later" clause.

---

## 1. Apple Metal Shader Converter (MSC)

- Product page: https://developer.apple.com/metal/shader-converter/. Downloads (Apple developer login): https://developer.apple.com/download/all/?q=metal%20shader%20converter
- **Latest version: 4.0 beta** (page checked 2026-12-03). Version table: "4.0: 2D compute derivatives; NaN/Inf optimization on by default"; "3.1: libmetalirconverter on iOS"; "3: function constants, framebuffer fetch, intersection function buffers, non-array texture types by default". The page says nothing about Metal 4 (`MTL4ArgumentTable` etc.). Check the 4.0 PDF manual for that (this belongs to the metal4.md item).
- **macOS arm64: yes.** A public MSC macOS dylib (an older release redistributed at `MethanePowered/MetalShaderConverterBinary`) is a **universal Mach-O (x86_64 + arm64)**. I checked the header bytes only; nothing was run. The x86_64 slice matters: CrossOver's Wine unix side is x86_64 (see dxmt.md), so our unix .so loads MSC under Rosetta. D3DMetal's private copy in CrossOver is x86_64 only (`.../D3DMetal.framework/Versions/A/Resources/libmetalirconverter.dylib`).
- Requirements (product page): macOS 13 and Xcode 15 to run the tool. Output needs Argument Buffers Tier 2 and macOS 14 or iOS 17.

### License text
The license is **not on the website**. It ships inside the installer package (the installer's licence pane and the install folder `/opt/metal-shaderconverter`; MSC is not installed on this Mac). I read the full English text from a **third-party redistribution of MSC 4.0 beta 3**:
- `LICENSE.metal-shaderconverter.rtf`, release `deps-metal-shaderconverter-4.0b3` of https://github.com/metalsharp/VKD3D-Proton-MacOS (asset hosted at `github.com/metalsharp/MetalVulkan/releases/download/deps-metal-shaderconverter-4.0b3/`). SHA-256 of the RTF: `20108dfe30663a2c6c717d9c5ca92486d9a4682c85c8ab344b20470feac8d0c3`.
- Title: "APPLE INC. SOFTWARE LICENSE AGREEMENT FOR METAL SHADER CONVERTER, For use on Apple-branded Systems".

Key clauses, quoted:
- **§1 Definitions**: "'Dynamic Libraries' means the Metal Shader Converter dynamic libraries having a '.dylib' file extension."
- **§2.A**: for everything *except* the Dynamic Libraries: "install, internally use, and test … for the sole purpose of developing and testing software for use on Apple-branded products". The CLI tool and docs are therefore **not** redistributable.
- **§2.B License to Dynamic Libraries**: "you are granted a limited, non-exclusive, non-transferable, copyright license to install, use, test, and **distribute** the Dynamic Libraries **for the sole purpose of shader conversion**."
- **§2.D**: no installing or running on non-Apple-branded devices, "or to enable others to do so". No rent, lease, lend, host, sell, or service-bureau use. Copies must keep all copyright and proprietary notices.
- **§2.E No Reverse Engineering**: no decompiling, disassembling or modifying, and no derivative works of the Apple Software.
- **"IMPORTANT NOTE"**: use only "in connection with non-copyrighted materials, materials in which you own the copyright, or materials you are authorized or legally permitted to use."

### Answer for our use case
- **Redistributing `libmetalirconverter.dylib` with our open-source layer: permitted**, as an unmodified, Apple-signed binary, used only to convert shaders, on Macs. Ship the Apple licence and acknowledgements RTFs next to it. Other projects already do this: metalsharp/VKD3D-Proton-MacOS (above); willfaust/Madeira (`docs/LICENSING.md`, which reads it the same way, §2.B/§2.D).
- **Alternative with zero risk:** don't bundle it. Users install MSC from Apple and we `dlopen` it from `/opt/metal-shaderconverter/lib` or a configured path. Recommendation: support both, and default to "user-installed" until the user has checked the text below.
- **`metal_irconverter_runtime.h`**: its file header says "Copyright 2023-2025 Apple Inc. Licensed under the Apache License, Version 2.0". The MSC manual says the same of its snippets. It may be redistributed and modified with attribution. The header ships with a `LICENSE.txt` (Apache-2.0) next to it (seen in the vendored copy at `MethanePowered/MetalShaderConverterBinary/include/metal_irconverter_runtime/`).
- **Wine / Windows games**: the licence says nothing about Wine, Windows or games. Two things limit us: "sole purpose of shader conversion" (that is exactly what we do), and the copyrighted-materials note. Converting shaders of a game the user has legally bought, so the user can run it, is a reasonable reading of "materials you are … legally permitted to use" (**UNVERIFIED legal reading**). CrossOver and D3DMetal do the same thing, commercially.
- **Linking an LGPL project against a proprietary dylib** is fine. The LGPL places conditions on people who link to *our* library, not on what our code loads. Load MSC with `dlopen`, so the layer still builds and runs (e.g. on the airconv path) without it.
- **What the user must check before we bundle MSC:** install the current MSC from Apple's downloads page (log in). Read the licence pane in the installer, or `/opt/metal-shaderconverter/**/LICENSE*` and `Acknowledgements*`. Confirm that §2.B (distribution of the Dynamic Libraries) is still in the version we bundle. I only saw the 4.0b3 text, through a third party; Apple's own copy may differ by version.
- An open Apple forum question (June 2026, unanswered) asks the same thing: https://developer.apple.com/forums/thread/829379

## 2. DXMT (github.com/3Shain/dxmt)

- `LICENSE` (in the clone): "Copyright (c) 2023-2026 Feifan He for CodeWeavers. DXMT is free software … GNU Lesser General Public License … version 2.1 … or (at your option) any later version." The full text is in `COPYING.LIB`. https://github.com/3Shain/dxmt/blob/main/LICENSE
- `LICENSE.OLD`: "Older releases of DXMT, up to v0.80, were distributed under … MIT License, Copyright (c) 2023 Feifan He". The licence change was commit `ec357fd582`, "chore: add LGPL license", 2026-04-25. v0.80 was tagged 2026-04-23.
- Per-file headers in new code: "Copyright 2026 Feifan He for CodeWeavers" (+ "Marc-Aurel Zent for CodeWeavers"), LGPL-2.1+. Examples: `src/dxmt/dxmt_command_queue.hpp`, `src/d3d12/*.cpp`, `src/airconv/air_signature.cpp`.
- **airconv** uses the same licence (LGPL-2.1+ headers, e.g. `src/airconv/dxbc_binding_rootsig.cpp`). It bundles Microsoft's DXBC parser, which is MIT (`libs/DXBCParser/ShaderBinary.h`: "Copyright (c) Microsoft Corporation. Licensed under the MIT License."). airconv links LLVM 15 (Apache-2.0 WITH LLVM-exception).
- Third-party code inside DXMT: DXVK-derived utilities, zlib (`src/util/dxvk.LICENSE`); submodules `NVIDIA/nvapi` (MIT) and `misyltoad/mingw-directx-headers`.
- CrossOver 26.3 ships DXMT (v0.72 per its changelog) in `/Applications/CrossOver.app/Contents/SharedSupport/CrossOver/lib/dxmt/`. CrossOver's `license.txt` still lists DXMT under MIT.

**Answer:**
- **Forking DXMT:** allowed. The fork must stay LGPL-2.1+ (we can't relicense to MIT or Apache).
- **Copying its Wine bridge (`src/winemetal`) into a project under another licence:**
  - compatible if the project is LGPL-2.1+, LGPL-3 or GPL;
  - not compatible with MIT/Apache/BSD, unless we take the bridge from the **v0.80 tag (MIT)**. That version already has the `macdrv_functions` HWND→CAMetalLayer path, but no `MTLResidencySet`, D3D12 or DXIL support, so it is weaker.
- **Non-licence caveat:** DXMT's `AGENTS.md` says "AI must not be used to generate code for contributions to this project." This does not limit forking or reuse. It does mean AI-written changes **cannot be upstreamed** to DXMT, and we should not present our work there as contributions.

## 3. vkd3d-proton (github.com/HansKristian-Work/vkd3d-proton)

- License: **LGPL-2.1-or-later** (`COPYING`: "Copyright 2016-2024 the vkd3d-proton project authors … LGPL … 2.1 … or any later version"; `LICENSE` = LGPL-2.1 text). https://github.com/HansKristian-Work/vkd3d-proton/blob/master/COPYING
- `tests/`: same licence, per-file headers (e.g. `tests/d3d12.c`: "Copyright 2016-2017 Józef Kucia for CodeWeavers … Valve Corporation … LGPL 2.1 or later"). Precompiled shader blobs live in `tests/shaders/*/headers/*.h`, so **no DXC is needed to build the tests**.
- **Obligations if we reuse the tests:**
  - Running them unmodified as a conformance suite against our `d3d12.dll`: none.
  - Vendoring them (keep them in a separate `tests/vkd3d-proton/` directory with their licence): sources stay LGPL. Anyone given test binaries must also be offered the source. Keep the copyright headers.
  - Copying **core** code (`libs/vkd3d/*`) into our layer makes those parts LGPL. That is fine if our project is LGPL-2.1+ too.
- **Building the test suite for Windows (from the build files):**
  - The top-level `meson.build` has `enable_tests` (`meson_options.txt`) → `subdir('tests')`. `tests/meson.build` builds `d3d12.exe` (all `d3d12_*.c`), `descriptor-performance.exe` and `pso-library-bloat.exe`.
  - On `vkd3d_platform == 'windows'`, `meson.build` sets `lib_d3d12 = find_library('d3d12')` and `lib_dxgi = find_library('dxgi')`. At runtime `tests/d3d12_crosstest.h` calls `LoadLibraryA("d3d12.dll")` (`get_d3d12_pfn`). So the Windows build runs against **whatever `d3d12.dll` the loader picks up**: the native driver on Windows, or our DLL under Wine with a `d3d12=n` override or the DLL next to the exe.
  - Not standalone: the tests link `vkd3d_common_dep`, so the whole tree must configure (submodules `subprojects/dxil-spirv` and `khronos/*`, `python3`, `glslang`, `widl`).
  - Build routes:
    - (a) Cross-compile from macOS/Linux: `meson setup --cross-file build-win64.txt -Denable_tests=true build && ninja -C build`. Needs mingw-w64 (`/opt/homebrew/bin/x86_64-w64-mingw32-gcc` exists on this Mac), `widl` (or `x86_64-w64-mingw32-widl`), `glslangValidator` and python3.
    - (b) On Windows (README "Building on Windows"): MSVC via `meson .. --backend vs2022 -Denable_tests=true`, or msys2 ucrt64 with `meson -Denable_tests=true; ninja`. This is the job for the Windows worker.
  - Test env vars (README): `VKD3D_TEST_FILTER`, `VKD3D_TEST_MATCH`, `VKD3D_TEST_EXCLUDE`, and `VKD3D_TEST_PLATFORM=wine|windows|other` (controls `todo`/`broken`).
- Non-licence caveat: vkd3d-proton's `AGENTS.md` says upstream communication is for humans only (no AI-authored issues or PRs).

## 4. Other references

- **Wine vkd3d** (https://gitlab.winehq.org/wine/vkd3d): LGPL-2.1-or-later (`COPYING`: "Copyright 2016-2026 the vkd3d project authors").
- **dxil-spirv** (https://github.com/HansKristian-Work/dxil-spirv): MIT (`LICENSE.MIT`, "Copyright (c) 2019-2022 Hans-Kristian Arntzen for Valve Corporation").
- **DirectXShaderCompiler / dxilconv** (https://github.com/microsoft/DirectXShaderCompiler, `projects/dxilconv`): University of Illinois/NCSA (LLVM Release License, `LICENSE.TXT`). `DxbcConverter.cpp` header: "Copyright (C) Microsoft Corporation … distributed under the University of Illinois Open Source License". Permissive; attribution required. Note: D3DMetal bundles Apple's build `libdxilconv.dylib` (`D3DMetal.framework/Versions/A/Resources/`). That copy is "Apple Software" under the GPTK licence, so **build dxilconv from Microsoft's source and never use Apple's copy**.
- **SPIRV-Cross** (https://github.com/KhronosGroup/SPIRV-Cross): Apache-2.0.
- (MoltenVK, for reference: Apache-2.0.)

## 5. Apple Game Porting Toolkit / D3DMetal

- Licence: "APPLE INC. SOFTWARE LICENSE AGREEMENT FOR GAME PORTING TOOLKIT, For use on Apple-branded Systems". It is inside the GPTK download (developer login). I read the text (GPTK 4.0 beta 2) from https://github.com/dbc-hbin/d3dmetal-redistributable (`License.rtf`). CrossOver's D3DMetal folder contains only an xxHash `LICENSE`, not the GPTK licence.
- **§2.A(i)**: "install, internally use, and test the Apple Software for the sole purpose of developing, testing, or evaluating video games for use on Apple-branded products". (ii) sublicensing to service providers. **(iii) distribute the Apple Software solely for non-commercial purposes** and according to §2.C.
- **§2.C**: Apple-branded devices only. No rent, lease, sell or host. The bundle must not be split up, except that "the Framework [D3DMetal.framework] in its entirety or any part of the Redistributables may be distributed separately", and still only non-commercially.
- **§2.D No Reverse Engineering**: no copying (beyond what is permitted), "decompile, reverse engineer, disassemble, attempt to derive the source code of, decrypt, modify, or create derivative works".
- **Use case:**
  - Running games on D3DMetal in CrossOver as a **comparison baseline** is "evaluating video games": OK.
  - **Observing behaviour at the public Metal API boundary** (an interposed Metal shim recording which Metal calls D3DMetal makes, Instruments traces) is not named as forbidden. It is not decompiling, disassembling or modifying the binary. Read conservatively, though, "reverse engineer" could cover systematic black-box analysis (**UNVERIFIED legal reading**).
  - Keep it to measuring *what Metal work is issued* (counts, fence patterns, encoder splits). Don't reproduce D3DMetal's internal data layouts from captures; derive ours from D3D12/MSC docs.
  - **Never** disassemble D3DMetal (including its private MSC/dxilconv copies), never ship any part of it, and never load its dylibs from our layer.
- **Redistribution:** we have no reason to redistribute it. If we did, only non-commercially and the framework whole. We won't.

## Recommendation

1. **Project licence: LGPL-2.1-or-later.**
   - It lets us copy current DXMT code (winemetal bridge, presenter, ring allocators, encoder optimizer, even airconv) and vkd3d-proton code or tests without relicensing questions.
   - It matches Wine, DXMT and vkd3d-proton, so code can flow back to the ecosystem.
   - Keep "or later". Apache-2.0 files (`metal_irconverter_runtime.h`, any SPIRV-Cross bits) are compatible with LGPL-**3** but not with LGPL-2.1-only. With "or later", the combined binary can be distributed under LGPL-3 terms.
   - Keep Apache-2.0 files as separately licensed files with their own `LICENSE`.
   - If we only use the MSC runtime header's ideas rather than the file, there is no issue at all.
2. **MSC:** `dlopen` it. Support both a user-installed copy and a bundled one. Bundle only after the user checks the §2.B wording in the licence shipped with the version we pick (section 1). Ship Apple's licence and acknowledgements next to the dylib, and never modify or re-sign it.
3. **dxilconv (if Q4 chooses it):** build from Microsoft's DXC source (NCSA). Never touch D3DMetal's copy.
4. **Tests:** vendor vkd3d-proton's tests in their own directory, keeping their LGPL headers, or build them from an unmodified checkout. Either is compatible with recommendation 1.
5. **Blockers:** none. Open items for the user:
   - (a) confirm MSC §2.B in the official installer text before bundling;
   - (b) accept that our work cannot be upstreamed to DXMT or vkd3d-proton as AI-generated contributions (both repos' `AGENTS.md`).
