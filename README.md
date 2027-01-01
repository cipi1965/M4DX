# M4DX

A direct **Direct3D 12 → Metal 4** translation layer for Wine on Apple Silicon. No Vulkan in the stack.

**Status: early test versions.** Several DirectX 12 games run (Horizon Zero Dawn, Hellblade, Satisfactory, Artisan); others have open problems, and there is no public release yet. DirectX 11 isn't supported.

## Using it
`tools/package/` makes a package for CrossOver 26 and Sikarugir (free, Wine 11 engine): one command turns M4DX on for a bottle, an app or a single game, and off again. CrossOver and Sikarugir's own programs aren't changed. Steps: [tools/package/README.txt](tools/package/README.txt).

## Why
D3DMetal, Apple's closed D3D12 layer, runs many games, but measurements show that a large part of its GPU time goes to how frames are translated: about 0.2 ms per empty pass against about 0.03 ms for the same pass written directly in Metal, plus a linear fence chain between passes. M4DX records each D3D12 submission first and then plans it: it merges passes, emits only the synchronization that's needed, and picks load/store actions. Metal 4 has an explicit model close to D3D12's, which makes this practical. See [PLAN.md](PLAN.md).

## Design in one paragraph
- **Windows side** (`d3d12.dll`, `dxgi.dll`): C++, built with llvm-mingw. It handles the COM objects and records command lists into a compact format.
- **macOS side**: Rust, using `objc2-metal`. It plans and emits Metal 4 work and converts shaders with Apple's Metal Shader Converter (DXIL → Metal IR).
- **Targets**: CrossOver 26 (x86_64 Wine under Rosetta) first, then ARM64 Wine 11.23+ (ARM64EC + native arm64).

## Repository
| Path | What |
|---|---|
| `PLAN.md` | Project plan, with phases and exit tests |
| `NOTES.md` | Current state and findings |
| `research/` | Phase 0 research: Metal 4 mapping, cost model, licenses, DXMT study, decisions |
| `bench/` | Standalone Metal 4 microbenchmarks (`encbench.m`, `fvbarrier.m`) and their results |
| `docs/flags.md` | All `M4DX_*` flags (environment variables) |
| `tools/app/` | The Mac app around that package: turns M4DX on and off with a switch (`build.sh`; `build.sh --test` opens no window) |
| `tools/package/` | The package for users, its `m4dx` command, and their test (`test.sh`) |
| `tools/env.sh` | Puts the toolchains on PATH |

Most people need no flags. How to set one, and what each does: [docs/flags.md](docs/flags.md).

## Building the benchmarks
```sh
clang -O2 -fobjc-arc -framework Metal -framework Foundation bench/encbench.m -o bench/encbench
bench/encbench all > results.csv     # needs macOS 26+ and an Apple GPU with Metal 4
```

## License
LGPL-3.0-or-later (see `LICENSE`, `COPYING.LESSER`, `COPYING`). The project was LGPL-2.1-or-later until 2026-12-04.
Apple's Metal Shader Converter is not part of this repository. Its dynamic library may be redistributed for shader conversion under Apple's license (§2.B).
