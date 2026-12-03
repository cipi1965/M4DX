// SPDX-License-Identifier: LGPL-2.1-or-later
//! Cost estimate of a plan with the measured models in research/cost_model.md. Covers encoder fixed costs, tile
//! load/store traffic and synchronisation only; shader work is excluded. Ratios between plans are more reliable than
//! the absolute values.

use crate::ir::Stage;
use crate::plan::{EncoderType, LoadAction, Plan};

#[derive(Clone, Copy, Debug)]
pub struct Model {
    pub name: &'static str,
    /// µs per render encoder and per compute encoder.
    pub render_fixed_us: f64,
    pub compute_fixed_us: f64,
    /// Effective tile load + store bandwidth, TB/s, fitted from full-screen split costs (compressible content: a lower bound).
    pub tile_tb_s: f64,
    /// µs per cross-encoder wait, per vertex→vertex barrier, per compute barrier.
    pub wait_us: f64,
    pub vertex_barrier_us: f64,
    pub compute_barrier_us: f64,
}

/// Apple M2 Pro 16-core GPU, macOS 27.0.1, `encbench --heat 2`.
pub const M2_PRO: Model = Model {
    name: "m2pro",
    render_fixed_us: 12.0,
    compute_fixed_us: 8.0,
    tile_tb_s: 1.3,
    wait_us: 5.0,
    vertex_barrier_us: 3.3,
    compute_barrier_us: 1.2,
};
/// Apple M5 Max 40-core GPU, macOS 27.2.1, `encbench --heat 2` (compute values from the cold run).
pub const M5_MAX: Model = Model {
    name: "m5max",
    render_fixed_us: 2.0,
    compute_fixed_us: 7.0,
    tile_tb_s: 3.8,
    wait_us: 3.0,
    vertex_barrier_us: 2.7,
    compute_barrier_us: 0.7,
};

#[derive(Clone, Debug, Default)]
pub struct Summary {
    pub render: usize,
    pub clear: usize,
    pub compute: usize,
    pub other_queue: usize,
    pub waits: usize,
    pub waits_vertex: usize,
    pub waits_fragment: usize,
    pub waits_later: usize,
    pub vertex_barriers: u32,
    pub compute_barriers: u32,
    pub loads: usize,
    pub clears: usize,
    pub dont_care_loads: usize,
    pub stores: usize,
    pub dont_care_stores: usize,
    pub memoryless: usize,
    pub tile_mb: f64,
    pub fixed_us: f64,
    pub tile_us: f64,
    pub sync_us: f64,
    pub total_us: f64,
    pub violations: usize,
}

impl Summary {
    pub fn encoders(&self) -> usize {
        self.render + self.clear + self.compute + self.other_queue
    }
}

pub fn summarize(p: &Plan, m: &Model) -> Summary {
    let mut s = Summary {
        violations: p.violations.len(),
        ..Default::default()
    };
    for e in &p.encoders {
        match e.ty {
            EncoderType::Render => s.render += 1,
            EncoderType::Clear => s.clear += 1,
            EncoderType::Compute => s.compute += 1,
            EncoderType::OtherQueue => s.other_queue += 1,
        }
        s.vertex_barriers += e.vertex_barriers;
        s.compute_barriers += e.compute_barriers;
        for &(_, st) in &e.waits {
            s.waits += 1;
            match st {
                Stage::Vertex => s.waits_vertex += 1,
                Stage::Fragment => s.waits_fragment += 1,
                _ => s.waits_later += 1,
            }
        }
        let render = matches!(e.ty, EncoderType::Render | EncoderType::Clear);
        s.fixed_us += if render {
            m.render_fixed_us
        } else {
            m.compute_fixed_us
        };
        for a in &e.attachments {
            match a.load {
                LoadAction::Load => {
                    s.loads += 1;
                    s.tile_mb += a.bytes / 1e6;
                }
                LoadAction::Clear => s.clears += 1,
                LoadAction::DontCare => s.dont_care_loads += 1,
            }
            if a.store {
                s.stores += 1;
                s.tile_mb += a.bytes / 1e6;
            } else {
                s.dont_care_stores += 1;
            }
            if a.load != LoadAction::Load && !a.store {
                s.memoryless += 1;
            }
        }
    }
    s.tile_us = s.tile_mb / m.tile_tb_s; // MB / (TB/s) = µs
    s.sync_us = s.waits as f64 * m.wait_us
        + s.vertex_barriers as f64 * m.vertex_barrier_us
        + s.compute_barriers as f64 * m.compute_barrier_us;
    s.total_us = s.fixed_us + s.tile_us + s.sync_us;
    s
}
