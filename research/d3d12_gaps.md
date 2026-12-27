<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# M4DX against vkd3d-proton and DXMT: what is missing (25 Dec 2026)

By reading: main 86e35a8 against vkd3d-proton's public master and DXMT f9bff57; the list of small faults was checked again on main 5eb8d4e (27 Dec). Nothing here was run unless it says so.
**None of the five games tested so far (HZD, Hellblade, Returnal, Satisfactory, Artisan) is known to hit any of it**, and none of it explains Returnal's GPU fault. The 15 faults that were fixed are in #377, #378 and #379.

## Features, most useful first

| # | Gap | Who needs it | Apple8 / Metal | Effort [guess] |
|---|---|---|---|---|
| 1 | 64-bit atomics and `Int64ShaderOps` (both reported as 0) | Unreal 5's Nanite and virtual shadow maps ask for SM 6.6 atomics | **only min and max on Apple8**, all from Apple9 | medium |
| 2 | ExecuteIndirect with vertex or index buffer views, or more than 8 root arguments: records nothing today | Halo Infinite, by vkd3d-proton's changelog | yes, by reading the arguments back | written on a local branch, not merged: opt-in review found three points |
| 3 | Tiled resources (`CreateReservedResource` fails) | AC Valhalla; Monster Hunter Wilds uses them | placement sparse textures; 16 KB tiles against D3D12's 64 KB | large |
| 4 | Barycentrics, 16-bit shader types (reported as 0) | Unreal 5 with mesh shaders; FSR variants | supported by Metal and listed by Apple's converter: probably tests and the answer | small |
| 5 | Mesh shaders | optional in Unreal 5 | yes; indirect mesh draws from Apple9 | medium |
| 6 | View instancing | Crimson Desert 1.04 and later, by vkd3d-proton's changelog | vertex amplification | medium |
| 7 | Device factory, `SDKConfiguration`, `ID3D12Device11` and later | no game named | software only | small to medium |
| 8 | Enhanced barriers | none requires them | yes | written on a local branch, opt-in; the review found UAV barriers that don't wait for readers |
| 9 | DXR | games that demand ray tracing | API yes; speed on Apple8 unknown | very large |
| 10 | Raster-ordered views, depth bounds | part of 12_1 and 12_2 | order groups yes; depth bounds are **ignored without an error on the M2 Pro** [measured], so only in the shader | medium |

- **Two answers contradict each other:** M4DX reports feature level 12_0 but no tiled resources, which 12_0 demands (tier 2). An app that asks only for the level can fail later. vkd3d-proton gives 12_0 only with tiled resources.
- SM 6.6 with `Int64ShaderOps` makes all 64-bit atomics on raw buffers mandatory. Apple8 has only min and max, so item 1 needs a decision there: emulate the rest, or answer generously.
- Not for us: conservative rasterization (no Metal API), sampler feedback, work graphs, variable-rate shading per draw.

## Small faults still on main 5eb8d4e

| Where | What goes wrong | Severity |
|---|---|---|
| `GetHeapProperties` | fails for every placed resource; D3D12 fails only for reserved ones | low-medium |
| `GetResourceAllocationInfo1` | the total is too small when a small MSAA resource is in the list: each size has to be rounded to its own alignment | low |
| `IDXGISwapChain::GetDevice` | refuses `ID3D12Device`; overlays may take their device there | medium |
| `CheckInterfaceSupport` | returns "unsupported", which is how games read the driver version | low-medium |
| `RegisterVideoMemoryBudgetChangeNotificationEvent` | `E_NOTIMPL`; an engine that treats it as fatal stops (Unreal 4 did with its neighbour) | low-medium |
| `WaitForVBlank` | rounds the wait down to whole milliseconds and can return early | low |
| `GetFullscreenDesc` | loses the refresh rate given at creation | low |
| `SetEventOnMultipleFenceCompletion` | more than 64 fences: `WaitForMultipleObjects` takes at most 64 | low |
| DLSS bridge | the render size is clamped to the size at creation: with dynamic resolution above it only a part of the picture is upscaled (GPU test) | medium |
| DLSS bridge | feature ids only go up, so each change of quality or resolution keeps the old scaler with its textures | medium |
| DLSS bridge | `GetFeatureRequirements` says "supported" for every feature, frame generation included | low |
| Residency | a buffer with `ALLOW_WRITE_WATCH` frees its pages at once while the Metal buffer may still be in use | low |

Two of the fixes tried for this list were wrong as first written, both found by an independent review: MSAA offsets (the total is wrong, not the offsets), and an event that could be set too early at a fence rewind.

## Faults of games that vkd3d-proton absorbs and M4DX doesn't

1. **A missing barrier** between drawing a target (or a compute write) and reading it. M4DX waits by stage, so it only hits if no other barrier lies in between. Possible defence: when a pass starts and earlier targets have had no Fragment-to-Fragment wait since, add one. Count first how many passes that touches.
2. **A resource released before the list that uses it is executed.** D3D12 forbids it. With nothing in flight M4DX frees it at once. Possible defence: hold released resources for a few presents, with a limit in MB.
3. **Descriptor index out of range** (Dragon's Dogma 2, Monster Hunter Wilds). vkd3d-proton checks the heap range by default since 3.2; M4DX has no check. Possible defence: a check in the DXIL pass, only where the index isn't constant.
4. **Root constant buffer read past its end** (Gray Zone Warfare). Root descriptors have no size, so our bounds check leaves them alone.

vkd3d-proton's per-shader entries were compared by hash with 6,436 dumped Returnal shaders, 477 of HZD, and 1,005 and 780 of two Satisfactory scenes: no match. That the hash covers the same bytes is likely, not confirmed.

## What DXMT handles and M4DX doesn't

- **Non-finite vertex positions:** DXMT replaces them so that the primitive is dropped. M4DX has no such step; what MSC does wasn't checked. A small test (NaN, +Inf, NaN in w only) would settle it.
- **Cube map edges:** DXMT gives cube maps a second sampler, because their author saw wrong edges with the game's address modes. M4DX passes the game's modes on. Test: six colours sampled across an edge with WRAP, CLAMP and BORDER.
- **Groupshared memory read back without a barrier:** MSC's coherency flag exists (`M4DX_MSC_FLAGS`), off by default. A reason to try it: block or noise patterns in a compute effect.
- **A Metal shader cache per game** through a private function. It gives no fps, and it may have no effect under Wine, because Metal keeps the first path it was given.

No frame-time gain for our games was found in DXMT. Clears, load actions, occlusion queries, residency and present are at least as far in M4DX.

## A warning about `M4DX_PSO_ARCHIVE=1`

On one M2 Pro (macOS 27.2.1) Metal's cache folder for the Wine process held **41 GB in 106,681 `gpuarchiver` folders**, against 684 MB of real shader cache [measured]. In most hours that were checked the number of new folders equals the number of pipeline archives written, so the switch is the likely cause.
**Not proven:** one block of 89,310 folders has no archives to match. Off is the default; whoever turns it on should watch that folder. Metal's own cache makes it unnecessary on a warm start ([pso_stutter.md](pso_stutter.md)).
