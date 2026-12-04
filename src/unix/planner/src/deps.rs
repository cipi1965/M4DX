// SPDX-License-Identifier: LGPL-3.0-or-later
//! Dependency analysis per (resource, mip), in a given node order.

use crate::ir::{Frame, Stage, Via};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EdgeKind {
    /// Read after write through memory.
    Raw,
    /// Read after write through tile memory (load, blend or depth test of an attachment).
    Load,
    /// Write after read.
    War,
    /// Write after write.
    Waw,
}

#[derive(Clone, Debug)]
pub struct Edge {
    /// Node indices into `Frame::nodes`.
    pub from: usize,
    pub to: usize,
    pub kind: EdgeKind,
    pub producer_stage: Stage,
    pub consumer_stage: Stage,
    pub producer_via: Via,
    pub consumer_via: Via,
    pub res: u32,
}

/// All raw / load / war / waw edges between nodes, visiting nodes in `order`. One edge per (from, to, kind, resource).
/// Discards and clears are ordinary writes here; load/store inference treats them as "contents undefined".
pub fn dependencies(f: &Frame, order: &[usize]) -> Vec<Edge> {
    #[derive(Clone, Copy)]
    struct Writer {
        node: usize,
        stage: Stage,
        via: Via,
    }
    let mut last_writer: HashMap<(u32, u32), Writer> = HashMap::new();
    let mut readers: HashMap<(u32, u32), Vec<(usize, Stage, Via)>> = HashMap::new();
    let mut seen: HashSet<(usize, usize, EdgeKind, u32)> = HashSet::new();
    let mut edges = Vec::new();
    for &i in order {
        let node = &f.nodes[i];
        for a in node.accesses.iter().filter(|a| !a.write) {
            for m in f.mips_of(a) {
                let key = (a.res, m);
                if let Some(w) = last_writer.get(&key) {
                    let kind = if a.via.is_tile_read() {
                        EdgeKind::Load
                    } else {
                        EdgeKind::Raw
                    };
                    if w.node != i && seen.insert((w.node, i, kind, a.res)) {
                        edges.push(Edge {
                            from: w.node,
                            to: i,
                            kind,
                            producer_stage: w.stage,
                            consumer_stage: a.stage,
                            producer_via: w.via,
                            consumer_via: a.via,
                            res: a.res,
                        });
                    }
                }
                readers.entry(key).or_default().push((i, a.stage, a.via));
            }
        }
        for a in node.accesses.iter().filter(|a| a.write) {
            for m in f.mips_of(a) {
                let key = (a.res, m);
                if let Some(w) = last_writer.get(&key)
                    && w.node != i
                    && seen.insert((w.node, i, EdgeKind::Waw, a.res))
                {
                    edges.push(Edge {
                        from: w.node,
                        to: i,
                        kind: EdgeKind::Waw,
                        producer_stage: w.stage,
                        consumer_stage: a.stage,
                        producer_via: w.via,
                        consumer_via: a.via,
                        res: a.res,
                    });
                }
                for &(r, rstage, rvia) in readers.get(&key).map(|v| v.as_slice()).unwrap_or(&[]) {
                    if r != i && seen.insert((r, i, EdgeKind::War, a.res)) {
                        edges.push(Edge {
                            from: r,
                            to: i,
                            kind: EdgeKind::War,
                            producer_stage: rstage,
                            consumer_stage: a.stage,
                            producer_via: rvia,
                            consumer_via: a.via,
                            res: a.res,
                        });
                    }
                }
                last_writer.insert(
                    key,
                    Writer {
                        node: i,
                        stage: a.stage,
                        via: a.via,
                    },
                );
                readers.remove(&key);
            }
        }
    }
    edges
}
