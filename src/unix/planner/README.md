<!-- SPDX-License-Identifier: LGPL-2.1-or-later -->
# m4dx-planner

The frame planner core as a pure-Rust library, with no Metal and no dependencies (PLAN §3.7; P2 split in #m4dx).
It's a port of the C++ prototype from PR #6 (`planner/planner.cpp`, results and rules in `planner/README.md`) and
gives **identical results on the 5 HZD frames**:

| scene | encoders straight / plan / reorder | est. µs on M2 Pro straight / plan / reorder | violations |
|---|---|---|---|
| canyonnat | 305 / 184 / 170 | 8965 / 4990 / 4295 | 0 |
| canyonfsr | 327 / 189 / 172 | 7922 / 4661 / 3914 | 0 |
| menufsr   | 304 / 185 / 168 | 7618 / 4537 / 3790 | 0 |
| nightfsr  | 332 / 185 / 178 | 7815 / 4403 / 4175 | 0 |
| oasisfsr  | 339 / 200 / 180 | 7999 / 4984 / 4115 | 0 |

Run on an Apple M2 Pro with macOS 27.0.1 and Rust stable. These are cost-model estimates, not GPU timings.

```sh
cd src/unix/planner
cargo test                                        # synthetic frames
M4DX_IR_DIR=/path/to/irs cargo test               # + real frames (tools/planner/export_ir.py; not in git)
cargo run --release --example plan -- frame.ir [m2pro|m5max]
```

## Layout
- `ir.rs` holds the frame IR (resources, nodes, accesses with stage and mip range, aliasing barriers, queue-op windows)
  and the parser for its text form.
- `deps.rs` builds raw / tile-load / war / waw edges per (resource, mip).
- `plan.rs` covers:
  - encoder building: merge rules, compute batching with barriers only where needed, clear folding;
  - load/store inference;
  - minimal waits with transitive reduction on bitsets;
  - conservative reordering;
  - the invariant check.
- `cost.rs` holds the M2 Pro and M5 Max models (hot `encbench --heat 2` numbers) and the summary.

The crate lives outside `m4dx-unix`'s dependency graph for now. To use it there, add
`m4dx-planner = { path = "planner" }` to `src/unix/Cargo.toml`. That needs no workspace, because the crate has no dependencies.

## What it needs from the recorded command stream (`include/m4dx/unixcalls.h`, P2+)
Per command-list node, in submission order:
- kind (render pass / dispatch / copy / clear / discard), queue, and ExecuteCommandLists index;
- draw count;
- per resource access: resource id, read/write, how (RTV, RTV with load or blend, DSV, depth test, SRV, UAV, UAV read,
  VB/IB, copy src/dst, clear, discard), the earliest pipeline stage (vertex / fragment / compute / blit), and the subresource range;
- aliasing barriers;
- queue ops (Signal / Wait / Present) as window boundaries.

For each resource: size, mip count, and bytes per texel (for the load/store cost).

The PE side already knows all of this when it records `OMSetRenderTargets`, root bindings, draws, and the `ResourceBarrier` states.
The binding-to-access mapping (which SRVs a draw reads) comes from root signatures and descriptor tables at draw time.

## Tile fusion (Options::FUSED, IR `F` lines)
A render pass whose pixel shader reads the open pass's colour target only at its own pixel joins that pass. It reads
the target from tile memory (framebuffer fetch), and its own targets become extra attachments: same size, at most 8
colours, one depth, and none touched earlier in the pass. Shader verdicts come from #12 (22 shaders: 3 own-pixel).
`tools/planner/export_ir.py frame_deps.json out.ir research/data/tile_fusion_candidates.csv research/data/tile_fusion_shaders.csv`
emits the `F` lines.

On the 5 HZD frames, 4–5 own-pixel reads give **2 fusions per frame**. The other reads fail the attachment or size rules
after reorder. That's −2 encoders and −40 µs on the M2 Pro (−12 µs on the M5 Max), about 1% of the planned overhead.
On HZD this lever is small, which matches #12. It stays in, behind an option, for games with more own-pixel post chains.
The 25 "unsure" pairs (own-pixel only for some SRV slots) need the bound register at run time. The layer will know it
at draw time, but the PIX-derived IR doesn't.
