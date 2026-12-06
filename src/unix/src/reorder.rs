// SPDX-License-Identifier: LGPL-3.0-or-later
//! M4DX_REORDER=1 (queue mode, opt-in): dependency-aware reordering of the work of one
//! ExecuteCommandLists call before it is encoded.
//!
//! Apple GPUs finish render passes in order on the fragment side (research/enc_fence.md): a small
//! producer pass encoded right after a big unrelated pass completes only when that pass does, so a
//! dispatch that consumes the small pass can't overlap the big one, whatever barrier or fence it
//! waits with. This module hoists such a dispatch run, together with the small passes it depends on,
//! ahead of big render passes it is provably independent of, so its producers aren't queued behind
//! unrelated fragment work.
//!
//! The call's command streams are split into items: render units (consecutive draws of one list with
//! the same render targets), compute units (consecutive dispatches), full-view clears, barriers, and
//! "stops" (everything else: copies, queries, ExecuteIndirect, resolves, UAV clears, aliasing
//! barriers, and whole lists that use queries, predication or stream output). For each compute unit
//! the planner scans back over a bounded window and builds:
//!   G: the compute unit plus the units it depends on (transitively), if they are small render passes
//!      or dispatches (they move along with it);
//!   M: the units G jumps over, each independent of every G unit after it;
//!   travelling barriers: barriers between them that concern G and none of M (they move with G).
//! Dependencies are the D3D12 ones, conservatively: two units that share an attachment; a UAV barrier
//! between two units that access UAVs (one writing); a transition of a resource between two units
//! that may access it in the states on either side, one of them a write state. Shader accesses are
//! unknown (bindless), so a dispatch or draw "may access" any resource in any shader-visible state.
//! A barrier that concerns both G and M stops the scan, and so does any stop item.
//!
//! The rewritten call is a sequence of synthetic lists (`Entry::List`), each a valid command stream:
//! a list that starts mid-way through an original list first replays that list's state-setting
//! records (pipeline, root arguments, render targets, ...) from its start. Markers tell the queue how
//! to encode a move (queue.rs, submit_now): `Begin(k)` saves the barrier state (SyncTail) before G,
//! G's lists are encoded `isolated` (its encoders take their waits as consumer barriers only and issue
//! no producer barriers, so M isn't ordered after G), `End(k)` puts the saved state back for M, and
//! `Merge(k)`, where G was, adds what G left pending, so the work after it is ordered as before.
use crate::handles;
use crate::wire;
use std::sync::Arc;

/// M4DX_REORDER: 0 off (default), 1 on, 2 `dry` (plan and log the moves, encode the original lists).
pub(crate) fn mode() -> u8 {
    static V: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *V.get_or_init(|| match std::env::var("M4DX_REORDER").as_deref() {
        Ok("1") => 1,
        Ok("dry") => 2,
        _ => 0,
    })
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// M4DX_REORDER_WINDOW (default 96): items scanned back from a compute unit.
fn window() -> usize {
    static V: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *V.get_or_init(|| env_usize("M4DX_REORDER_WINDOW", 96))
}

/// M4DX_REORDER_SMALL (default 16): draws a render unit may have to move along with a dispatch.
fn small() -> u32 {
    static V: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *V.get_or_init(|| env_usize("M4DX_REORDER_SMALL", 16)) as u32
}

/// M4DX_REORDER_MIN_DRAWS (default 32): draws the jumped-over render units must have for a move.
fn min_draws() -> u32 {
    static V: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *V.get_or_init(|| env_usize("M4DX_REORDER_MIN_DRAWS", 32)) as u32
}

/// M4DX_REORDER_ASSUME (dry mode only, for estimating what better knowledge would allow; never
/// used to encode): `uav` render units access no UAVs; `srv` render units read no resources through
/// shader-visible states (only their attachments); `all` both.
fn assume() -> (bool, bool) {
    static V: std::sync::OnceLock<(bool, bool)> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        if mode() != 2 {
            return (false, false);
        }
        match std::env::var("M4DX_REORDER_ASSUME").as_deref() {
            Ok("uav") => (true, false),
            Ok("srv") => (false, true),
            Ok("all") => (true, true),
            _ => (false, false),
        }
    })
}

/// One item of the rewritten call.
pub(crate) enum Entry {
    /// A command stream; `isolated`: it holds moved (hoisted) work.
    List(Vec<u8>, bool),
    Begin(usize),
    End(usize),
    Merge(usize),
}

#[derive(Clone, Copy)]
struct Rec {
    off: usize,
    size: usize,
    op: u32,
}

#[derive(Clone)]
enum Kind {
    Render { att: Vec<u64>, draws: u32, uav: bool, uav_w: bool, movable: bool },
    Compute { n: u32 },
    Clear { tex: u64 },
    Barrier { res: u64, before: u32, after: u32 },
    Stop,
}

struct Item {
    list: usize,
    /// Indices of its records (action records: draws, dispatches, the barrier, ...), increasing.
    recs: Vec<usize>,
    kind: Kind,
    moved: bool,
}

impl Item {
    fn first(&self) -> usize {
        self.recs[0]
    }
    fn last(&self) -> usize {
        *self.recs.last().unwrap()
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Slot {
    Item(usize),
    Begin(usize),
    End(usize),
    Merge(usize),
}

fn is_state(op: u32) -> bool {
    matches!(
        op,
        wire::M4DX_OP_NOP
            | wire::M4DX_OP_SET_PIPELINE
            | wire::M4DX_OP_SET_RENDER_TARGETS
            | wire::M4DX_OP_SET_VIEWPORTS
            | wire::M4DX_OP_SET_SCISSORS
            | wire::M4DX_OP_SET_TOPOLOGY
            | wire::M4DX_OP_SET_VERTEX_BUFFERS
            | wire::M4DX_OP_SET_ROOT_SIGNATURE
            | wire::M4DX_OP_SET_DESCRIPTOR_HEAPS
            | wire::M4DX_OP_SET_ROOT_TABLE
            | wire::M4DX_OP_SET_ROOT_DESCRIPTOR
            | wire::M4DX_OP_SET_ROOT_CONSTANTS
            | wire::M4DX_OP_SET_INDEX_BUFFER
            | wire::M4DX_OP_SET_BLEND_FACTOR
            | wire::M4DX_OP_SET_STENCIL_REF
            | wire::M4DX_OP_SET_STENCIL_REFS
            | wire::M4DX_OP_SET_DEPTH_BIAS
    )
}

/// Records that make a whole list a stop: state that later records depend on in ways a replay of
/// state records can't rebuild (open queries, predication, stream output) or GPU-driven work.
fn opaque(op: u32) -> bool {
    matches!(op, wire::M4DX_OP_WRITE_QUERY | wire::M4DX_OP_SET_PREDICATION | wire::M4DX_OP_SO_SET_TARGETS | wire::M4DX_OP_EXECUTE_INDIRECT)
}

fn read<T: Copy>(b: &[u8]) -> Option<T> {
    (b.len() >= size_of::<T>()).then(|| unsafe { std::ptr::read_unaligned(b.as_ptr() as *const T) })
}

fn records(bytes: &[u8]) -> Option<Vec<Rec>> {
    let mut v = Vec::new();
    let mut off = 0;
    while bytes.len() - off >= size_of::<wire::m4dx_cmd_header>() {
        let h: wire::m4dx_cmd_header = read(&bytes[off..])?;
        let size = h.size as usize;
        if size < size_of::<wire::m4dx_cmd_header>() || size > bytes.len() - off {
            return None;
        }
        v.push(Rec { off, size, op: h.op as u32 });
        off += size;
    }
    Some(v)
}

fn attachments(r: &wire::m4dx_cmd_set_render_targets) -> Vec<u64> {
    let mut v: Vec<u64> = r.rt[..r.count.min(8) as usize].iter().map(|v| v.texture).filter(|t| *t != 0).collect();
    if r.has_depth & 1 != 0 && r.depth.texture != 0 {
        v.push(r.depth.texture);
    }
    v
}

/// The items of one list.
fn items_of(list: usize, bytes: &[u8], recs: &[Rec], out: &mut Vec<Item>) {
    if recs.iter().any(|r| opaque(r.op)) {
        out.push(Item { list, recs: (0..recs.len()).filter(|i| !is_state(recs[*i].op)).collect(), kind: Kind::Stop, moved: false });
        if out.last().unwrap().recs.is_empty() {
            out.pop();
        }
        return;
    }
    let mut rts: Option<usize> = None; // record index of the current SET_RENDER_TARGETS
    let mut pipe: Option<Arc<crate::pipeline::Pipeline>> = None;
    let mut topology = 0u32;
    // The item the next draw or dispatch may extend (none after any other item).
    let mut open: Option<usize> = None;
    let rec_bytes = |i: usize| &bytes[recs[i].off..recs[i].off + recs[i].size];
    for (i, r) in recs.iter().enumerate() {
        let b = rec_bytes(i);
        match r.op {
            wire::M4DX_OP_SET_RENDER_TARGETS => {
                // A different render target set closes the open render unit.
                if let Some(o) = rts {
                    if rec_bytes(o)[8..] != b[8..] {
                        if matches!(open.map(|k| &out[k].kind), Some(Kind::Render { .. })) {
                            open = None;
                        }
                    }
                }
                rts = Some(i);
            }
            wire::M4DX_OP_SET_PIPELINE => {
                if let Some(c) = read::<wire::m4dx_cmd_set_handle>(b) {
                    if let Some(p) = unsafe { handles::pipeline(c.handle) } {
                        pipe = Some(p);
                    } else if unsafe { handles::compute_pipeline(c.handle) }.is_none() {
                        pipe = None;
                    }
                }
            }
            wire::M4DX_OP_SET_TOPOLOGY => {
                if let Some(c) = read::<wire::m4dx_cmd_set_u32>(b) {
                    topology = c.value;
                }
            }
            op if is_state(op) => {}
            wire::M4DX_OP_DRAW | wire::M4DX_OP_DRAW_INDEXED => {
                let att = rts.and_then(|o| read::<wire::m4dx_cmd_set_render_targets>(rec_bytes(o))).map(|r| attachments(&r)).unwrap_or_default();
                let (uav, uav_w, plain) = match &pipe {
                    Some(p) => (p.uav_access, p.writes_uavs, p.emu.is_none() && p.so.is_none() && !p.skip),
                    None => (true, true, false),
                };
                // Strip draws with an index buffer may need M4DX's index rewrite (an internal pass).
                let movable = plain && !(r.op == wire::M4DX_OP_DRAW_INDEXED && matches!(topology, 3 | 5));
                if let Some(k) = open {
                    if let Kind::Render { att: a, draws, uav: u, uav_w: w, movable: m } = &mut out[k].kind {
                        if *a == att {
                            *draws += 1;
                            *u |= uav;
                            *w |= uav_w;
                            *m &= movable;
                            out[k].recs.push(i);
                            continue;
                        }
                    }
                }
                out.push(Item { list, recs: vec![i], kind: Kind::Render { att, draws: 1, uav, uav_w, movable }, moved: false });
                open = Some(out.len() - 1);
            }
            wire::M4DX_OP_DISPATCH => {
                if let Some(k) = open {
                    if let Kind::Compute { n } = &mut out[k].kind {
                        *n += 1;
                        out[k].recs.push(i);
                        continue;
                    }
                }
                out.push(Item { list, recs: vec![i], kind: Kind::Compute { n: 1 }, moved: false });
                open = Some(out.len() - 1);
            }
            wire::M4DX_OP_BARRIER => {
                let kind = match read::<wire::m4dx_cmd_barrier>(b) {
                    // Aliasing barriers (no resource, other states) order everything.
                    Some(c) if c.texture != 0 || (c.state_before == 0x8 && c.state_after == 0x8) => {
                        Kind::Barrier { res: c.texture, before: c.state_before, after: c.state_after }
                    }
                    _ => Kind::Stop,
                };
                out.push(Item { list, recs: vec![i], kind, moved: false });
                open = None;
            }
            wire::M4DX_OP_CLEAR_RTV | wire::M4DX_OP_CLEAR_DSV => {
                let (tex, rect) = if r.op == wire::M4DX_OP_CLEAR_RTV {
                    read::<wire::m4dx_cmd_clear_rtv>(b).map_or((0, 1), |c| (c.texture, c.has_rect))
                } else {
                    read::<wire::m4dx_cmd_clear_dsv>(b).map_or((0, 1), |c| (c.texture, c.has_rect))
                };
                let kind = if rect == 0 && tex != 0 { Kind::Clear { tex } } else { Kind::Stop };
                out.push(Item { list, recs: vec![i], kind, moved: false });
                open = None;
            }
            _ => {
                out.push(Item { list, recs: vec![i], kind: Kind::Stop, moved: false });
                open = None;
            }
        }
    }
}

// --- D3D12 access model -------------------------------------------------------------------------

const WRITE_STATES: u32 = 0x4 | 0x8 | 0x10 | 0x100 | 0x400 | 0x1000;
const KNOWN_STATES: u32 = 0x1 | 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40 | 0x80 | 0x100 | 0x200 | 0xc00 | 0x3000;

fn is_write(state: u32) -> bool {
    state == 0 || state & WRITE_STATES != 0
}

fn att(k: &Kind) -> &[u64] {
    match k {
        Kind::Render { att, .. } => att,
        Kind::Clear { tex } => std::slice::from_ref(tex),
        _ => &[],
    }
}

fn uav(k: &Kind) -> (bool, bool) {
    match k {
        Kind::Render { .. } if assume().0 => (false, false),
        Kind::Render { uav, uav_w, .. } => (*uav, *uav_w),
        Kind::Compute { .. } => (true, true),
        _ => (false, false),
    }
}

/// Unit `k` may access resource `x` while it is in `state`.
fn may_access(k: &Kind, x: u64, state: u32) -> bool {
    let shader = matches!(k, Kind::Compute { .. }) || (matches!(k, Kind::Render { .. }) && !assume().1);
    if state == 0 || state & !KNOWN_STATES != 0 {
        return true; // COMMON (promotion), or unknown
    }
    let attached = att(k).contains(&x);
    (state & (0x4 | 0x10) != 0 && attached)
        || (state & 0x20 != 0 && (attached || shader))
        || (state & 0x8 != 0 && uav(k).0)
        || (state & (0x1 | 0x40 | 0x80 | 0x100 | 0x200) != 0 && shader)
        || (state & 0x2 != 0 && matches!(k, Kind::Render { .. }))
}

/// Barrier `b` orders accesses unit `k` makes on its near side (`after_side` false: `k` precedes it
/// and may access the resource in its 'before' state) or far side (`k` follows it, 'after' state).
fn relevant(b: &Kind, k: &Kind, after_side: bool) -> bool {
    match *b {
        Kind::Barrier { res: 0, .. } => uav(k).0,
        Kind::Barrier { res, before, after } => (is_write(before) || is_write(after)) && may_access(k, res, if after_side { after } else { before }),
        _ => true,
    }
}

fn res_of(k: &Kind) -> u64 {
    match k {
        Kind::Barrier { res, .. } => *res,
        _ => 0,
    }
}

// --- planning -----------------------------------------------------------------------------------

struct Planner<'a> {
    items: Vec<Item>,
    order: Vec<Slot>,
    recs: Vec<Vec<Rec>>,
    streams: &'a [Vec<u8>],
    moves: usize,
    log: Vec<String>,
}

impl Planner<'_> {
    fn kind_at(&self, pos: usize) -> Option<&Kind> {
        match self.order[pos] {
            Slot::Item(i) => Some(&self.items[i].kind),
            _ => None,
        }
    }

    /// Unit at `a` must stay before unit at `g` (a < g, current order).
    fn dep(&self, a: usize, g: usize) -> bool {
        let (ka, kg) = (self.kind_at(a).unwrap(), self.kind_at(g).unwrap());
        if att(ka).iter().any(|x| att(kg).contains(x)) {
            return true;
        }
        let (ua, wa) = uav(ka);
        let (ug, wg) = uav(kg);
        // Per resource: 'before' state of its first transition after `a`, 'after' of its last before `g`.
        let mut tr: Vec<(u64, u32, u32)> = Vec::new();
        for p in a + 1..g {
            match self.kind_at(p) {
                Some(Kind::Barrier { res: 0, .. }) => {
                    if ua && ug && (wa || wg) {
                        return true;
                    }
                }
                Some(Kind::Barrier { res, before, after }) => match tr.iter_mut().find(|t| t.0 == *res) {
                    Some(t) => t.2 = *after,
                    None => tr.push((*res, *before, *after)),
                },
                Some(Kind::Stop) | None => return true,
                _ => {}
            }
        }
        tr.iter().any(|&(x, s, t)| (is_write(s) || is_write(t)) && may_access(ka, x, s) && may_access(kg, x, t))
    }

    /// Unit `k`, before every travelling barrier, would lose the ordering one of them gives it: it may
    /// access UAVs ahead of a travelling UAV barrier, or a resource in the state it is in before the
    /// first travelling transition of that resource, with a write on either side of that chain.
    fn travel_conflict(&self, k: &Kind, travel: &[usize]) -> bool {
        let mut t: Vec<usize> = travel.to_vec();
        t.sort_unstable();
        let mut seen: Vec<u64> = Vec::new();
        for &b in &t {
            match self.kind_at(b) {
                Some(Kind::Barrier { res: 0, .. }) => {
                    if uav(k).0 {
                        return true;
                    }
                }
                Some(Kind::Barrier { res, before, .. }) if !seen.contains(res) => {
                    seen.push(*res);
                    let write = is_write(*before)
                        || t.iter().any(|&x| matches!(self.kind_at(x), Some(Kind::Barrier { res: r, after, .. }) if r == res && is_write(*after)));
                    if write && may_access(k, *res, *before) {
                        return true;
                    }
                }
                Some(Kind::Barrier { .. }) => {}
                _ => return true,
            }
        }
        false
    }

    /// Tries to hoist the compute unit at position `pc`.
    fn try_hoist(&mut self, pc: usize) {
        let mut g: Vec<usize> = vec![pc];
        let mut travel: Vec<usize> = Vec::new();
        let mut m: Vec<usize> = Vec::new();
        let mut p = pc;
        let mut j = pc;
        let mut scanned = 0;
        let mut why = "start";
        while j > 0 && scanned < window() {
            j -= 1;
            scanned += 1;
            let k = match self.order[j] {
                Slot::Item(i) if !self.items[i].moved => &self.items[i].kind,
                _ => {
                    why = "marker";
                    break;
                }
            };
            match k {
                Kind::Stop => {
                    why = "stop";
                    break;
                }
                Kind::Barrier { .. } => {
                    // Every unit found so far follows it.
                    let rg = g.iter().any(|&x| relevant(k, self.kind_at(x).unwrap(), true));
                    let rm = m.iter().any(|&x| relevant(k, self.kind_at(x).unwrap(), true));
                    if rg && rm {
                        why = match k {
                            Kind::Barrier { res: 0, .. } => "uav_barrier_both",
                            _ => "transition_both",
                        };
                        break;
                    }
                    // Transitions of one resource don't get split between the two streams.
                    let r = res_of(k);
                    let split = r != 0 && {
                        let mut others = (j + 1..=pc).filter(|x| res_of(self.kind_at(*x).unwrap_or(&Kind::Stop)) == r);
                        others.any(|x| travel.contains(&x) != rg)
                    };
                    if split {
                        why = "transition_split";
                        break;
                    }
                    if rg {
                        travel.push(j);
                    }
                }
                _ => {
                    if g.iter().any(|&x| self.dep(j, x)) {
                        // G's render units must all come before its dispatches: a render unit that
                        // waits for a dispatch of G would hold up the render work behind it (render
                        // encoders start in order), so G would run serially ahead of M after all.
                        let g_render = g.iter().any(|&x| matches!(self.kind_at(x), Some(Kind::Render { .. })));
                        let joins = match k {
                            Kind::Render { draws, movable, .. } => *movable && *draws <= small(),
                            Kind::Compute { .. } => !g_render,
                            // A full-view clear of a producer's attachment moves along with it.
                            Kind::Clear { .. } => true,
                            _ => false,
                        };
                        if !joins {
                            why = match k {
                                Kind::Render { movable: false, .. } => "dep_render_unmovable",
                                Kind::Render { .. } => "dep_render_big",
                                Kind::Compute { .. } => "dep_compute_feeds_render",
                                _ => "dep_clear",
                            };
                            break;
                        }
                        g.push(j);
                    } else {
                        // It would end up after a travelling barrier it is on the near side of, or it's
                        // compute work (dispatches keep their order unless they depend on each other).
                        if matches!(k, Kind::Compute { .. }) {
                            why = "indep_compute";
                            break;
                        }
                        if self.travel_conflict(k, &travel) {
                            why = "travel_conflict";
                            break;
                        }
                        m.push(j);
                    }
                }
            }
            p = j;
            if scanned == window() {
                why = "window";
            }
        }
        if crate::passlog::on() {
            let md: u32 = m.iter().map(|&x| match self.kind_at(x) { Some(Kind::Render { draws, .. }) => *draws, _ => 0 }).sum();
            let n = match self.kind_at(pc) { Some(Kind::Compute { n }) => *n, _ => 0 };
            let desc = |pos: usize| match self.order[pos] {
                Slot::Item(i) => {
                    let it = &self.items[i];
                    let k = match &it.kind {
                        Kind::Render { att, draws, uav, movable, .. } => format!("R{draws}{}{}[{}]", if *uav { "u" } else { "" }, if *movable { "" } else { "!" }, att.iter().map(|a| format!("{a:x}")).collect::<Vec<_>>().join(",")),
                        Kind::Compute { n } => format!("C{n}"),
                        Kind::Clear { tex } => format!("K[{tex:x}]"),
                        Kind::Barrier { res, before, after } => format!("B[{res:x}:{before:x}>{after:x}]"),
                        Kind::Stop => format!("S{}", self.recs[it.list][it.first()].op),
                    };
                    format!("{}.{}:{k}", it.list, it.first())
                }
                _ => "marker".to_string(),
            };
            let at = if why == "start" || why == "window" { String::new() } else { desc(j) };
            let gs: Vec<String> = g.iter().rev().map(|&x| desc(x)).collect();
            self.log.push(format!("Z try n {n} g {} m {} m_draws {md} scanned {scanned} why {why} at {at} G {}", g.len(), m.len(), gs.join(" ")));
        }
        // Nothing to jump over at the front: start at the first M unit.
        let Some(&first_m) = m.iter().min() else { return };
        // G units and travelling barriers before the first M unit already precede all of M.
        let p = first_m.max(p);
        // Without a render producer in G there is nothing to gain: a dispatch isn't held up by render
        // work queued before it unless it waits for it (research/enc_fence.md), and it waits only for
        // its producers. Moving its render producers ahead of unrelated big passes is what helps, so
        // what counts is the render work they jump.
        // M4DX_REORDER_ANY=1 (measurement): move dispatch runs without render producers too.
        let any = std::env::var_os("M4DX_REORDER_ANY").is_some();
        let first_gr = g.iter().copied().filter(|&x| x >= first_m && matches!(self.kind_at(x), Some(Kind::Render { .. }))).min();
        let Some(first_gr) = first_gr.or(any.then_some(pc)) else {
            if crate::passlog::on() {
                self.log.push("Z skip no_render_producer".to_string());
            }
            return;
        };
        let mdraws: u32 = m.iter().filter(|&&x| x < first_gr).map(|&x| match self.kind_at(x) { Some(Kind::Render { draws, .. }) => *draws, _ => 0 }).sum();
        if mdraws < min_draws() {
            if crate::passlog::on() {
                self.log.push(format!("Z skip small_jump {mdraws}"));
            }
            return;
        }
        // G units and travelling barriers before p stay where they are.
        let moving: Vec<usize> = {
            let mut v: Vec<usize> = g.iter().chain(travel.iter()).copied().filter(|&x| x >= p).collect();
            v.sort_unstable();
            v
        };
        let staying: Vec<usize> = (p..=pc).filter(|x| !moving.contains(x)).collect();
        if crate::passlog::on() && std::env::var_os("M4DX_REORDER_VERBOSE").is_some() {
            for x in p..=pc {
                let d = match self.order[x] {
                    Slot::Item(i) => {
                        let it = &self.items[i];
                        let k = match &it.kind {
                            Kind::Render { att, draws, uav, .. } => format!("R{draws}{}[{}]", if *uav { "u" } else { "" }, att.iter().map(|a| format!("{a:x}")).collect::<Vec<_>>().join(",")),
                            Kind::Compute { n } => format!("C{n}"),
                            Kind::Clear { tex } => format!("K[{tex:x}]"),
                            Kind::Barrier { res, before, after } => format!("B[{res:x}:{before:x}>{after:x}]"),
                            Kind::Stop => "S".to_string(),
                        };
                        format!("{}.{}:{k}", it.list, it.first())
                    }
                    _ => "marker".to_string(),
                };
                self.log.push(format!("Z   {} {d}", if moving.contains(&x) { "G" } else { "m" }));
            }
        }
        let k = self.moves;
        self.moves += 1;
        if crate::passlog::on() {
            let (mut gd, mut gn, mut gu) = (0u32, 0u32, 0usize);
            for &x in &moving {
                match self.kind_at(x) {
                    Some(Kind::Render { draws, .. }) => {
                        gd += draws;
                        gu += 1;
                    }
                    Some(Kind::Compute { n }) => {
                        gn += n;
                        gu += 1;
                    }
                    _ => {}
                }
            }
            let mu = staying.iter().filter(|&&x| !matches!(self.kind_at(x), Some(Kind::Barrier { .. }))).count();
            let lists = {
                let mut l: Vec<usize> = staying.iter().filter_map(|&x| match self.order[x] { Slot::Item(i) => Some(self.items[i].list), _ => None }).collect();
                l.dedup();
                l.len()
            };
            self.log.push(format!("Z move {k} g_units {gu} g_draws {gd} g_dispatches {gn} travel {} m_units {mu} m_draws {mdraws} m_lists {lists}", travel.iter().filter(|&&x| x >= p).count()));
        }
        let mut new = Vec::with_capacity(self.order.len() + 3);
        new.extend_from_slice(&self.order[..p]);
        new.push(Slot::Begin(k));
        for &x in &moving {
            if let Slot::Item(i) = self.order[x] {
                self.items[i].moved = true;
            }
            new.push(self.order[x]);
        }
        new.push(Slot::End(k));
        new.extend(staying.iter().map(|&x| self.order[x]));
        new.push(Slot::Merge(k));
        new.extend_from_slice(&self.order[pc + 1..]);
        self.order = new;
    }

    /// Dry mode, M4DX_REORDER_SINK: per compute unit, the render work after it that doesn't depend on it
    /// (up to the first unit that does, a stop or another compute unit): what moving those render units
    /// ahead of it would let it overlap.
    fn sink_report(&mut self) {
        for c in 0..self.order.len() {
            if !matches!(self.kind_at(c), Some(Kind::Compute { .. })) {
                continue;
            }
            let (mut units, mut draws, mut why) = (0, 0, "end");
            for u in c + 1..self.order.len() {
                match self.kind_at(u) {
                    Some(Kind::Barrier { .. }) => continue,
                    Some(Kind::Render { draws: d, .. }) => {
                        if self.dep(c, u) {
                            why = "consumer";
                            break;
                        }
                        units += 1;
                        draws += d;
                    }
                    Some(Kind::Clear { .. }) => {
                        if self.dep(c, u) {
                            why = "consumer";
                            break;
                        }
                    }
                    Some(Kind::Compute { .. }) => {
                        why = "compute";
                        break;
                    }
                    _ => {
                        why = "stop";
                        break;
                    }
                }
            }
            let n = match self.kind_at(c) { Some(Kind::Compute { n }) => *n, _ => 0 };
            self.log.push(format!("Z sink n {n} units {units} draws {draws} why {why}"));
        }
    }

    /// The rewritten call.
    fn emit(&self) -> Vec<Entry> {
        let mut out = Vec::new();
        let mut run: Vec<usize> = Vec::new();
        let mut isolated = false;
        let flush = |run: &mut Vec<usize>, out: &mut Vec<Entry>, isolated: bool| {
            if run.is_empty() {
                return;
            }
            let l = self.items[run[0]].list;
            let (recs, bytes) = (&self.recs[l], &self.streams[l]);
            let first = self.items[run[0]].first();
            let last = self.items[*run.last().unwrap()].last();
            let mut mine = vec![false; last + 1 - first];
            for &i in run.iter() {
                for &r in &self.items[i].recs {
                    mine[r - first] = true;
                }
            }
            let mut v = Vec::new();
            for (i, r) in recs.iter().enumerate().take(last + 1) {
                if is_state(r.op) || (i >= first && mine[i - first]) {
                    v.extend_from_slice(&bytes[r.off..r.off + r.size]);
                }
            }
            out.push(Entry::List(v, isolated));
            run.clear();
        };
        for s in &self.order {
            match *s {
                Slot::Item(i) => {
                    if let Some(&q) = run.last() {
                        if self.items[q].list != self.items[i].list || self.items[i].first() <= self.items[q].last() {
                            flush(&mut run, &mut out, isolated);
                        }
                    }
                    run.push(i);
                }
                Slot::Begin(k) => {
                    flush(&mut run, &mut out, isolated);
                    isolated = true;
                    out.push(Entry::Begin(k));
                }
                Slot::End(k) => {
                    flush(&mut run, &mut out, isolated);
                    isolated = false;
                    out.push(Entry::End(k));
                }
                Slot::Merge(k) => {
                    flush(&mut run, &mut out, isolated);
                    out.push(Entry::Merge(k));
                }
            }
        }
        flush(&mut run, &mut out, isolated);
        out
    }
}

/// Plans the reordering of one call's lists. None: nothing moves (encode the lists as they are).
pub(crate) fn plan(streams: &[Vec<u8>]) -> Option<Vec<Entry>> {
    let mut items = Vec::new();
    let mut recs = Vec::with_capacity(streams.len());
    for (l, s) in streams.iter().enumerate() {
        let r = records(s)?;
        items_of(l, s, &r, &mut items);
        recs.push(r);
    }
    if !items.iter().any(|i| matches!(i.kind, Kind::Compute { .. })) {
        return None;
    }
    let order = (0..items.len()).map(Slot::Item).collect();
    let mut pl = Planner { items, order, recs, streams, moves: 0, log: Vec::new() };
    // Last compute unit first: a chain of dependent dispatches and small passes moves as one group,
    // gathered back from its end. Earlier candidates then lie before every moved range (a range holds
    // no compute unit it didn't move), so their scans never meet its markers.
    let n = pl.items.len();
    for c in (0..n).rev() {
        if pl.items[c].moved || !matches!(pl.items[c].kind, Kind::Compute { .. }) {
            continue;
        }
        let Some(pc) = pl.order.iter().position(|s| *s == Slot::Item(c)) else { continue };
        pl.try_hoist(pc);
    }
    if mode() == 2 && crate::passlog::on() && std::env::var_os("M4DX_REORDER_SINK").is_some() {
        pl.sink_report();
    }
    if crate::passlog::on() && !pl.log.is_empty() {
        crate::passlog::write(&pl.log);
    }
    if pl.moves == 0 || mode() == 2 {
        return None;
    }
    Some(pl.emit())
}
