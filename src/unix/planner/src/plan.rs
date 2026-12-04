// SPDX-License-Identifier: LGPL-2.1-or-later
//! Planning: encoders (merge + clear folding), load/store inference, waits (with transitive reduction),
//! conservative reordering, and the invariant check against the frame's dependencies.

use crate::deps::{Edge, EdgeKind};
use crate::ir::{Frame, NodeKind, Stage, Via};
use std::collections::{BTreeSet, HashMap, HashSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadAction {
    Load,
    Clear,
    DontCare,
}

#[derive(Clone, Debug)]
pub struct Attachment {
    pub res: u32,
    pub mip: u32,
    pub depth: bool,
    pub load: LoadAction,
    pub store: bool,
    /// Bytes of the attachment at its mip (width × height × bytes per texel).
    pub bytes: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncoderType {
    /// Render encoder with draws.
    Render,
    /// Render encoder that only clears (a clear that could not be folded into a later pass).
    Clear,
    /// Compute encoder on the direct queue: dispatches, copies, UAV clears.
    Compute,
    /// Work on a copy or compute queue.
    OtherQueue,
}

#[derive(Clone, Debug)]
pub struct Encoder {
    pub ty: EncoderType,
    pub queue: u32,
    pub window: u32,
    /// Node indices in encoding order.
    pub nodes: Vec<usize>,
    pub attachments: Vec<Attachment>,
    pub draws: u32,
    /// Vertex→vertex barriers inside the encoder.
    pub vertex_barriers: u32,
    /// Barriers between dispatches inside a compute encoder.
    pub compute_barriers: u32,
    /// Passes fused into this one through tile memory (Options::fuse).
    pub fused: u32,
    pub lists: BTreeSet<String>,
    /// (producer encoder, stage to wait before), after transitive reduction.
    pub waits: Vec<(usize, Stage)>,
}

#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub encoders: Vec<Encoder>,
    /// Encoder of each node; `None` for discards (no GPU work).
    pub encoder_of: Vec<Option<usize>>,
    pub violations: Vec<String>,
}

#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Merge render nodes with identical attachments, and consecutive compute work, into one encoder.
    pub merge: bool,
    /// Turn a clear into the Clear load action of the next pass on the target.
    pub fold_clears: bool,
    /// Infer DontCare loads / stores; otherwise every attachment is Load/Store.
    pub infer_load_store: bool,
    /// Linear wait chain (every encoder waits for the previous one) instead of minimal waits.
    pub chain: bool,
    /// Tile fusion: a pass whose pixel shader reads the open pass's target only at its own pixel joins that pass and
    /// reads the target from tile memory (framebuffer fetch); its own targets become extra attachments.
    pub fuse: bool,
}

impl Options {
    /// One D3D12 node = one encoder, Load/Store everywhere, linear chain: the naive baseline.
    pub const STRAIGHT: Options = Options {
        merge: false,
        fold_clears: false,
        infer_load_store: false,
        chain: true,
        fuse: false,
    };
    pub const FULL: Options = Options {
        merge: true,
        fold_clears: true,
        infer_load_store: true,
        chain: false,
        fuse: false,
    };
    /// FULL plus tile fusion.
    pub const FUSED: Options = Options {
        fuse: true,
        ..Options::FULL
    };
}

/// Tile fusion check for render node `i` against the open render encoder `enc` (nodes `members`). Every dependency
/// on the encoder must be either legal inside one pass (`can_merge`) or an own-pixel read of one of its colour targets.
/// The node's targets must have the encoder's size, not be touched by the encoder's nodes, not add a second depth
/// target, and keep the pass within 8 colour attachments. Returns (new attachments, vertex barriers).
fn fusable(
    f: &Frame,
    i: usize,
    enc: &Encoder,
    in_edges: &[&Edge],
    members: &HashSet<usize>,
) -> Option<(Vec<(u32, u32, bool)>, u32)> {
    let node = &f.nodes[i];
    let target_res: HashSet<u32> = enc
        .attachments
        .iter()
        .filter(|a| !a.depth)
        .map(|a| a.res)
        .collect();
    let is_fusion_edge = |e: &&Edge| {
        e.kind == EdgeKind::Raw
            && members.contains(&e.from)
            && e.consumer_via == Via::Srv
            && e.consumer_stage == Stage::Fragment
            && e.producer_via == Via::Rtv
            && target_res.contains(&e.res)
            && node.own_pixel.contains(&e.res)
    };
    if !in_edges.iter().any(is_fusion_edge) {
        return None;
    }
    let rest: Vec<&Edge> = in_edges
        .iter()
        .filter(|e| !is_fusion_edge(e))
        .copied()
        .collect();
    let vb = can_merge(&rest, members)?;
    let size = |res: u32, mip: u32| {
        f.resources
            .get(&res)
            .map(|r| ((r.width >> mip).max(1), (r.height >> mip).max(1)))
    };
    let pass_size = enc.attachments.first().and_then(|a| size(a.res, a.mip))?;
    let have: HashSet<(u32, u32)> = enc.attachments.iter().map(|a| (a.res, a.mip)).collect();
    let mut new = Vec::new();
    for (res, mip, depth) in attachments_of(f, i) {
        if have.contains(&(res, mip)) {
            continue;
        }
        if size(res, mip) != Some(pass_size)
            || (depth && enc.attachments.iter().any(|a| a.depth))
            || members
                .iter()
                .any(|&m| f.nodes[m].accesses.iter().any(|a| a.res == res))
        {
            return None;
        }
        new.push((res, mip, depth));
    }
    let colours =
        enc.attachments.iter().filter(|a| !a.depth).count() + new.iter().filter(|a| !a.2).count();
    (colours <= 8).then_some((new, vb))
}

/// (resource, mip, is_depth) of every attachment a node writes, sorted.
fn attachments_of(f: &Frame, n: usize) -> Vec<(u32, u32, bool)> {
    let mut a: Vec<(u32, u32, bool)> = f.nodes[n]
        .accesses
        .iter()
        .filter(|x| x.write && x.via.is_attachment_write())
        .map(|x| (x.res, x.first_mip(), x.via == Via::Dsv))
        .collect();
    a.sort();
    a.dedup();
    a
}

/// Can a node with incoming edges `in_edges` join the open render encoder holding `members`? Rules measured in
/// Phase 0: tile reads are ordered by the tile; same-attachment writes are in raster order; VS-write → VS-read through
/// memory needs a vertex→vertex barrier (honoured, ~3 µs). Anything the fragment stage writes that a later draw reads
/// through memory forces a split (fragment→vertex barriers are not honoured, bench/fvbarrier.m; fragment→fragment
/// not verified, so split). Returns the number of vertex barriers needed, or None.
fn can_merge(in_edges: &[&Edge], members: &HashSet<usize>) -> Option<u32> {
    let mut vertex_barrier = 0;
    for e in in_edges.iter().filter(|e| members.contains(&e.from)) {
        match e.kind {
            EdgeKind::Load => continue,
            EdgeKind::Waw
                if e.producer_via.is_attachment_write() && e.consumer_via.is_attachment_write() =>
            {
                continue;
            }
            EdgeKind::War
                if e.consumer_via.is_attachment_write()
                    && e.consumer_stage == Stage::Fragment
                    && e.producer_via.is_tile_read() =>
            {
                continue;
            }
            _ => {}
        }
        if e.producer_stage == Stage::Vertex && e.consumer_stage == Stage::Vertex {
            vertex_barrier = 1;
            continue;
        }
        return None;
    }
    Some(vertex_barrier)
}

fn attachment_bytes(f: &Frame, res: u32, mip: u32) -> f64 {
    f.resources.get(&res).map_or(0.0, |r| {
        (r.width >> mip).max(1) as f64 * (r.height >> mip).max(1) as f64 * r.bytes_per_texel
    })
}

/// Builds the encoders for the nodes in `order`.
pub fn build(f: &Frame, order: &[usize], edges: &[Edge], opt: Options) -> Plan {
    let n = f.nodes.len();
    let mut in_edges: Vec<Vec<&Edge>> = vec![Vec::new(); n];
    for e in edges {
        in_edges[e.to].push(e);
    }
    let mut p = Plan {
        encoder_of: vec![None; n],
        ..Default::default()
    };
    let mut open: HashMap<u32, usize> = HashMap::new();
    let mut members: HashMap<usize, HashSet<usize>> = HashMap::new();
    let mut since_barrier: HashMap<usize, HashSet<usize>> = HashMap::new();
    let mut pending_clear: HashSet<(u32, u32)> = HashSet::new();
    let mut folded: Vec<usize> = Vec::new(); // positions in `order`
    for (k, &i) in order.iter().enumerate() {
        let node = &f.nodes[i];
        let q = node.queue;
        if let Some(&e) = open.get(&q)
            && p.encoders[e].window != node.window
        {
            open.remove(&q);
        }
        if node.kind == NodeKind::Discard {
            if let Some(&e) = open.get(&q) {
                let enc = &p.encoders[e];
                if enc.ty == EncoderType::Render
                    && node
                        .accesses
                        .iter()
                        .any(|a| enc.attachments.iter().any(|t| t.res == a.res))
                {
                    open.remove(&q);
                }
            }
            continue;
        }
        let is_clear = matches!(node.kind, NodeKind::ClearRt | NodeKind::ClearDs);
        if opt.fold_clears
            && is_clear
            && let Some(ca) = node.accesses.iter().find(|a| a.write)
        {
            let mut fold = false;
            for &j in &order[k + 1..] {
                let m = &f.nodes[j];
                if m.window != node.window || m.queue != q {
                    break;
                }
                if !m.accesses.iter().any(|a| a.res == ca.res) {
                    continue;
                }
                fold = m.kind == NodeKind::Render
                    && m.accesses
                        .iter()
                        .any(|a| a.res == ca.res && a.write && a.via.is_attachment_write());
                break;
            }
            if fold {
                pending_clear.insert((ca.res, ca.first_mip()));
                folded.push(k);
                continue;
            }
        }
        let ty = match node.kind {
            NodeKind::Render => EncoderType::Render,
            NodeKind::ClearRt | NodeKind::ClearDs => EncoderType::Clear,
            _ if q != 1 => EncoderType::OtherQueue,
            _ => EncoderType::Compute,
        };
        let mut join = None;
        if opt.merge
            && let Some(&e) = open.get(&q)
            && p.encoders[e].ty == ty
        {
            match ty {
                EncoderType::Render => {
                    let mine: Vec<(u32, u32)> =
                        attachments_of(f, i).iter().map(|a| (a.0, a.1)).collect();
                    let mut theirs: Vec<(u32, u32)> = p.encoders[e]
                        .attachments
                        .iter()
                        .map(|a| (a.res, a.mip))
                        .collect();
                    theirs.sort();
                    if mine == theirs
                        && let Some(vb) = can_merge(&in_edges[i], &members[&e])
                    {
                        p.encoders[e].vertex_barriers += vb;
                        join = Some(e);
                    } else if opt.fuse
                        && let Some((new, vb)) =
                            fusable(f, i, &p.encoders[e], &in_edges[i], &members[&e])
                    {
                        for (res, mip, depth) in new {
                            let load = if pending_clear.remove(&(res, mip)) {
                                LoadAction::Clear
                            } else {
                                LoadAction::Load
                            };
                            p.encoders[e].attachments.push(Attachment {
                                res,
                                mip,
                                depth,
                                load,
                                store: true,
                                bytes: attachment_bytes(f, res, mip),
                            });
                        }
                        p.encoders[e].vertex_barriers += vb;
                        p.encoders[e].fused += 1;
                        join = Some(e);
                    }
                }
                EncoderType::Compute | EncoderType::OtherQueue => {
                    let since = since_barrier.entry(e).or_default();
                    if in_edges[i].iter().any(|ed| since.contains(&ed.from)) {
                        p.encoders[e].compute_barriers += 1;
                        since.clear();
                    }
                    join = Some(e);
                }
                EncoderType::Clear => {}
            }
        }
        let e = match join {
            Some(e) => e,
            None => {
                let mut atts = Vec::new();
                let list: Vec<(u32, u32, bool)> = if is_clear {
                    node.accesses
                        .iter()
                        .filter(|a| a.write)
                        .map(|a| (a.res, a.first_mip(), node.kind == NodeKind::ClearDs))
                        .take(1)
                        .collect()
                } else if ty == EncoderType::Render {
                    attachments_of(f, i)
                } else {
                    Vec::new()
                };
                for (res, mip, depth) in list {
                    let mut load = if is_clear {
                        LoadAction::Clear
                    } else {
                        LoadAction::Load
                    };
                    if pending_clear.remove(&(res, mip)) {
                        load = LoadAction::Clear;
                    }
                    atts.push(Attachment {
                        res,
                        mip,
                        depth,
                        load,
                        store: true,
                        bytes: attachment_bytes(f, res, mip),
                    });
                }
                p.encoders.push(Encoder {
                    ty,
                    queue: q,
                    window: node.window,
                    nodes: Vec::new(),
                    attachments: atts,
                    draws: 0,
                    vertex_barriers: 0,
                    compute_barriers: 0,
                    fused: 0,
                    lists: BTreeSet::new(),
                    waits: Vec::new(),
                });
                let e = p.encoders.len() - 1;
                open.insert(q, e);
                e
            }
        };
        let enc = &mut p.encoders[e];
        enc.nodes.push(i);
        enc.draws += node.draws;
        enc.lists.insert(node.list.clone());
        p.encoder_of[i] = Some(e);
        members.entry(e).or_default().insert(i);
        if matches!(ty, EncoderType::Compute | EncoderType::OtherQueue) {
            since_barrier.entry(e).or_default().insert(i);
        }
    }
    // a folded clear belongs to the encoder of the next node that touches its target
    for k in folded {
        let i = order[k];
        let Some(ca) = f.nodes[i].accesses.iter().find(|a| a.write) else {
            continue;
        };
        if let Some(&m) = order[k + 1..]
            .iter()
            .find(|&&m| f.nodes[m].accesses.iter().any(|a| a.res == ca.res))
        {
            p.encoder_of[i] = p.encoder_of[m];
        }
    }
    if opt.infer_load_store {
        infer_load_store(f, order, &mut p);
    }
    p
}

/// Load: DontCare if the contents are undefined (after a discard or an aliasing barrier), else Load (or the folded
/// Clear). Store: DontCare if the next access in frame order, wrapping into the next frame, overwrites the whole
/// subresource (clear, discard, copy destination) or an aliasing barrier follows; else Store.
fn infer_load_store(f: &Frame, order: &[usize], p: &mut Plan) {
    let mut pos = vec![0usize; f.nodes.len()];
    for (k, &i) in order.iter().enumerate() {
        pos[i] = k;
    }
    let mut accesses: HashMap<u32, Vec<(usize, Via, bool)>> = HashMap::new();
    let mut aliasing: HashMap<u32, Vec<usize>> = HashMap::new();
    for (k, &i) in order.iter().enumerate() {
        for &r in &f.nodes[i].aliasing {
            aliasing.entry(r).or_default().push(k);
        }
        for a in &f.nodes[i].accesses {
            accesses.entry(a.res).or_default().push((k, a.via, a.write));
        }
    }
    for enc in p
        .encoders
        .iter_mut()
        .filter(|e| matches!(e.ty, EncoderType::Render | EncoderType::Clear))
    {
        let first = enc.nodes.iter().map(|&i| pos[i]).min().unwrap_or(0);
        let last = enc.nodes.iter().map(|&i| pos[i]).max().unwrap_or(0);
        for at in &mut enc.attachments {
            let acc = accesses.get(&at.res).map(|v| v.as_slice()).unwrap_or(&[]);
            let alias = aliasing.get(&at.res).map(|v| v.as_slice()).unwrap_or(&[]);
            if at.load == LoadAction::Load {
                let prev = acc.iter().rfind(|x| x.0 < first);
                let prev_pos = prev.map(|x| x.0 as isize).unwrap_or(-1);
                let aliased = alias.iter().any(|&p| p <= first && p as isize > prev_pos);
                if prev.is_some_and(|x| x.1 == Via::Discard) || aliased {
                    at.load = LoadAction::DontCare;
                }
            }
            let next = acc
                .iter()
                .find(|x| x.0 > last)
                .or_else(|| acc.iter().find(|x| x.0 < first));
            let overwritten = next.is_some_and(|x| x.2 && x.1.is_full_overwrite());
            let aliased_after = alias.iter().any(|&p| p > last);
            at.store = !overwritten && !aliased_after;
        }
    }
}

/// Waits: each encoder waits on its producer encoders (any edge kind) before the earliest stage that consumes them,
/// after a transitive reduction (every encoder is assumed to signal after its last stage). Then checks that every
/// cross-encoder edge is ordered and covered by a wait path, and records violations.
pub fn synchronize(f: &Frame, edges: &[Edge], p: &mut Plan, chain: bool) {
    let n = p.encoders.len();
    let words = n.div_ceil(64);
    let mut producers: Vec<HashMap<usize, Stage>> = vec![HashMap::new(); n];
    for e in edges {
        let (Some(a), Some(b)) = (p.encoder_of[e.from], p.encoder_of[e.to]) else {
            continue;
        };
        if a == b {
            continue;
        }
        let st = match e.consumer_stage {
            Stage::None => Stage::Fragment,
            s => s,
        };
        producers[b]
            .entry(a)
            .and_modify(|s| *s = (*s).min(st))
            .or_insert(st);
    }
    let mut reach = vec![vec![0u64; words]; n];
    let set = |r: &mut Vec<u64>, i: usize| r[i / 64] |= 1 << (i % 64);
    let get = |r: &Vec<u64>, i: usize| r[i / 64] >> (i % 64) & 1 == 1;
    for b in 0..n {
        p.encoders[b].waits.clear();
        if chain {
            if b > 0 {
                p.encoders[b].waits.push((b - 1, Stage::Vertex));
                reach[b] = reach[b - 1].clone();
                set(&mut reach[b], b - 1);
            }
            continue;
        }
        let mut ps: Vec<(usize, Stage)> = producers[b].iter().map(|(&a, &s)| (a, s)).collect();
        ps.sort_by(|x, y| y.0.cmp(&x.0)); // latest producer first: it covers most of the others
        for (a, st) in ps {
            if get(&reach[b], a) {
                continue;
            }
            p.encoders[b].waits.push((a, st));
            set(&mut reach[b], a);
            let ra = reach[a].clone();
            for (w, x) in reach[b].iter_mut().zip(ra) {
                *w |= x;
            }
        }
    }
    p.violations.clear();
    for e in edges {
        let (Some(a), Some(b)) = (p.encoder_of[e.from], p.encoder_of[e.to]) else {
            continue;
        };
        if a == b {
            continue; // legal by construction (can_merge / compute barriers)
        }
        let (from, to) = (f.nodes[e.from].id, f.nodes[e.to].id);
        if a > b && p.encoders[a].queue == p.encoders[b].queue {
            p.violations
                .push(format!("order {from}->{to} {:?}", e.kind));
        } else if !get(&reach[b], a) {
            p.violations
                .push(format!("unsynced {from}->{to} {:?}", e.kind));
        }
    }
}

/// Conservative reordering: a render node moves back to right after the latest earlier render node with identical
/// attachments in the same window and queue, if it passes no node that it depends on. Returns (order, moves).
pub fn reorder(f: &Frame, edges: &[Edge]) -> (Vec<usize>, usize) {
    let mut order: Vec<usize> = (0..f.nodes.len()).collect();
    let dep: HashSet<(usize, usize)> = edges.iter().map(|e| (e.from, e.to)).collect();
    let atts: Vec<Vec<(u32, u32, bool)>> =
        (0..f.nodes.len()).map(|i| attachments_of(f, i)).collect();
    let mut moves = 0;
    for k in 1..order.len() {
        let v = order[k];
        let node = &f.nodes[v];
        if node.kind != NodeKind::Render {
            continue;
        }
        let same = |j: usize| {
            let m = &f.nodes[j];
            m.kind == NodeKind::Render && m.queue == node.queue && atts[j] == atts[v]
        };
        let mut target = None;
        for j in (0..k).rev() {
            let u = order[j];
            if f.nodes[u].window != node.window {
                break;
            }
            if dep.contains(&(u, v)) {
                if same(u) {
                    target = Some(j);
                }
                break;
            }
            if same(u) {
                target = Some(j);
                break;
            }
        }
        if let Some(t) = target
            && t + 1 != k
        {
            order.remove(k);
            order.insert(t + 1, v);
            moves += 1;
        }
    }
    (order, moves)
}
