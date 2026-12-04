// SPDX-License-Identifier: LGPL-2.1-or-later
//! M4DX frame planner (PLAN.md §3.7): turns one recorded D3D12 frame into the Metal 4 encoders, load/store actions,
//! in-encoder barriers and cross-encoder waits the layer emits, and checks the result against every dependency of the
//! frame. Pure Rust, no Metal: the unix side feeds it the recorded command stream and emits what it returns.
//!
//! Port of the C++ prototype (planner/planner.cpp on branch planner-proto, PR #6), same rules and results, with two
//! fixes: write-after-read edges keep the reader's access kind, and attachment depth flags stay paired when sorted.

pub mod cost;
pub mod deps;
pub mod ir;
pub mod plan;

pub use cost::{M2_PRO, M5_MAX, Model, Summary, summarize};
pub use deps::{Edge, EdgeKind, dependencies};
pub use ir::{Frame, parse};
pub use plan::{Options, Plan};

/// The three plans compared in planner/README.md.
pub struct Comparison {
    pub straight: Plan,
    pub planned: Plan,
    pub reordered: Plan,
    /// Reordered plus tile fusion (needs own-pixel reads in the frame: IR `F` lines).
    pub fused: Plan,
    pub edges: Vec<Edge>,
    pub moves: usize,
}

/// Plans a frame three ways: straight (1 node = 1 encoder, Load/Store, chain), planned (merge, clear folding,
/// load/store inference, minimal waits) and reordered (planned after conservative reordering). All three are checked
/// against the dependencies of the recorded order.
pub fn plan_frame(f: &Frame) -> Comparison {
    let order: Vec<usize> = (0..f.nodes.len()).collect();
    let edges = dependencies(f, &order);
    let (reordered_order, moves) = plan::reorder(f, &edges);
    let mut straight = plan::build(f, &order, &edges, Options::STRAIGHT);
    plan::synchronize(f, &edges, &mut straight, true);
    let mut planned = plan::build(f, &order, &edges, Options::FULL);
    plan::synchronize(f, &edges, &mut planned, false);
    let mut reordered = plan::build(f, &reordered_order, &edges, Options::FULL);
    plan::synchronize(f, &edges, &mut reordered, false);
    let mut fused = plan::build(f, &reordered_order, &edges, Options::FUSED);
    plan::synchronize(f, &edges, &mut fused, false);
    Comparison {
        straight,
        planned,
        reordered,
        fused,
        edges,
        moves,
    }
}
