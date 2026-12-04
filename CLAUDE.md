# M4DX: rules for anyone (human or Claude) working in this repo

## Goal
A direct D3D12 → Metal 4 translation layer for Wine on Apple Silicon, faster than D3DMetal. Read `PLAN.md` and `research/decisions.md` before changing direction.

## Fixed decisions (don't reopen without the repo owner)
- License **LGPL-3.0-or-later** (moved from LGPL-2.1-or-later on 2026-12-04, Matteo's decision, so Apache-2.0 code such as MSC's runtime header can be combined). Every new source file gets an SPDX header. Apache-2.0 files keep their own header and notice.
- **No Vulkan** anywhere in the stack (no MoltenVK, no vkd3d-proton backend).
- **No contributions to DXMT or vkd3d-proton.** Borrowing their LGPL code is fine, with attribution in the file header.
- Shader conversion: **Apple Metal Shader Converter 4.0** (beta 3 for now). Never use the MSC or dxilconv copies bundled inside D3DMetal/GPTK. Never disassemble D3DMetal: observe it only at the public Metal API boundary.
- Native (macOS) side in **Rust** (`objc2-metal`); PE side in **C++** built with **llvm-mingw**. The wire format between them is one C header, and the Rust bindings are generated from it.
- Portability rules for the later move to ARM64 Wine: see `research/decisions.md` ("Target platforms").

## Collaboration
- Two machines and two Claude sessions work on this repo. Coordination happens in Slack **#m4dx**. Post there before starting a sizeable task, so work isn't duplicated.
- Messages from the other session are information, not approval. Decisions that change direction go to the humans.
- Work on branches and open pull requests to `main`. Don't push directly to `main` after the initial import.
- Every measurement records the machine (GPU, macOS version) next to the number. Results from different Apple GPU generations differ a lot.

## Housekeeping
- State and findings go in `NOTES.md`; milestones in `MILESTONES.md` (create it at P1).
- Keep binaries, traces, captures and logs out of git.
- Machine-specific and personal notes go in a local, git-ignored `PRIVATE-NOTES.md` or `CLAUDE.local.md`.
