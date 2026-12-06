// SPDX-License-Identifier: LGPL-3.0-or-later
//! Which D3D12 barriers order anything: a census (M4DX_BARRIER_CENSUS=1, with M4DX_PASSLOG) and a
//! diagnostic that issues only those (M4DX_DIAG_NEEDED_ONLY=1). Both off by default; research/
//! barrier_ceiling.md.
//!
//! A D3D12 barrier orders the accesses before it against those after it: a transition those of its
//! resource, a UAV barrier the UAV accesses. Recording it later in the list, past work that touches
//! none of what it orders, keeps every ordering D3D12 asks for. So a deferrable barrier (a transition,
//! or a UAV barrier) is held back here, and the work after it is checked one command at a time against
//! what the held barriers order, with the resources each command may access resolved like
//! M4DX_DISPATCH_OVERLAP does (crate::uavres: root arguments, descriptor tables, vertex/index buffers,
//! attachments, copy and clear operands). The held barriers are recorded (all of them, in their order)
//! right before the first command that
//! - accesses a resource a held transition names, or
//! - accesses a resource written through a UAV since the last UAV barrier that was recorded, or writes
//!   one accessed through a UAV since then, while a UAV barrier is held, or
//! - touches a resource placed in a heap that another resource used since the last NULL barrier that
//!   was recorded, while a NULL barrier is held: captures before wire v31 (#184) record aliasing barriers
//!   like UAV barriers (texture 0; `m4dx-replay --uav-barriers` turns both into UAV barriers), so a
//!   NULL barrier may also be an aliasing barrier between two resources sharing memory, or
//! - may access anything (unresolved bindings, ExecuteIndirect, predication, stream output, emulated
//!   stages, commands not known here), or is another barrier (aliasing with its states).
//! A UAV barrier with no UAV access since the last recorded one orders nothing and is dropped.
//! At the end of a list the held barriers are recorded (`Nf l`). Handing them to the next list of the
//! call instead (with the SyncTail) changed HZD's images (0.04 % of pixels, vertical streaks, also with
//! M4DX_QUEUE_THREADS=1; only with depth transitions held; research/barrier_ceiling.md), so it isn't
//! done; the held state that crosses a list boundary is only the UAV and heap access bookkeeping.
//!
//! `M4DX_BARRIER_CENSUS=1` keeps every barrier where it is and only runs the bookkeeping: passlog
//! lines `Nd <u|t>` (a barrier would be held), `N0` (a UAV barrier that orders nothing), `Nf <why>
//! <n>` (n held barriers would be recorded here: t transition hit, u UAV hit, m same heap (aliasing),
//! a the command may access anything, d an earlier UAV access is unknown, o another barrier, l list
//! end), and for every Metal
//! barrier M4DX issues an `M <site> <after> <before> <origin bits>` line (WHY_* below).
//! `M4DX_DIAG_NEEDED_ONLY=1` holds them back for real (replay/research only: wrong resolution would
//! mean missing barriers).
use crate::uavres::ANY;

/// 0 off, 1 census (M4DX_BARRIER_CENSUS=1), 2 hold barriers back (M4DX_DIAG_NEEDED_ONLY=1).
pub fn mode() -> u8 {
    static V: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        let on = |k: &str| std::env::var(k).is_ok_and(|v| v.trim() == "1");
        if on("M4DX_DIAG_NEEDED_ONLY") {
            eprintln!("m4dx: M4DX_DIAG_NEEDED_ONLY=1: D3D12 barriers are held back until work needs them (diagnostic)");
            2
        } else if on("M4DX_BARRIER_CENSUS") {
            1
        } else {
            0
        }
    })
}

pub fn on() -> bool {
    mode() != 0
}

pub fn holds() -> bool {
    mode() == 2
}

// Origin bits of a Metal barrier (`M` lines; queue.rs Sync::why). D3D12 barriers have a status:
// _D held (no work needed them yet), _N recorded because work needed them, _U recorded because
// something was unknown (or at a list end without a SyncTail).
pub const WHY_UAV_D: u32 = 0x1;
pub const WHY_UAV_N: u32 = 0x2;
pub const WHY_UAV_U: u32 = 0x4;
pub const WHY_TR_D: u32 = 0x8;
pub const WHY_TR_N: u32 = 0x10;
pub const WHY_TR_U: u32 = 0x20;
/// Aliasing (and any other barrier without a resource that isn't a UAV barrier).
pub const WHY_ALIAS: u32 = 0x40;
/// M4DX's own work: copies, clears, resolves, internal passes, query resolves.
pub const WHY_INT: u32 = 0x80;
/// The list-start rule (render-target and depth writes stay ordered across lists).
pub const WHY_LSTART: u32 = 0x100;
/// A render pass writes attachments an earlier pass wrote (render-target write order).
pub const WHY_RT: u32 = 0x200;
/// Pending from the previous list without its origin (no M4DX_LIST_CARRY).
pub const WHY_CARRY: u32 = 0x400;
/// Timestamp resolves.
pub const WHY_TS: u32 = 0x800;

/// Status of the D3D12 barriers recorded now: 0 held, 1 needed, 2 unknown.
pub fn why_d3d12(uav: bool, status: u8) -> u32 {
    let b = [WHY_UAV_D, WHY_UAV_N, WHY_UAV_U][status.min(2) as usize];
    if uav { b } else { b << 3 }
}

/// Held D3D12 bits turned into needed (`unk` false) or unknown ones.
pub fn promote(w: u32, unk: bool) -> u32 {
    let held = w & (WHY_UAV_D | WHY_TR_D);
    if held == 0 {
        return w;
    }
    (w & !held) | if unk { held << 2 } else { held << 1 }
}

/// A Metal barrier for the census (`M` line).
pub fn log(site: &str, after: usize, before: usize, why: u32) {
    if on() {
        crate::passlog::ev(|| format!("M {site} {after:x} {before:x} {why:x}"));
    }
}

/// What one command may access (uavres keys; ANY: unknown). `uacc`/`uwr`: through UAVs.
#[derive(Default, Clone, Debug)]
pub struct Access {
    pub acc: Vec<u64>,
    pub wr: Vec<u64>,
    pub uacc: Vec<u64>,
    pub uwr: Vec<u64>,
    /// (heap, resource) of the resources placed in a heap (aliasing, `mem`).
    pub mem: Vec<(u64, u64)>,
}

fn add(v: &mut Vec<u64>, k: u64) {
    if !v.contains(&k) {
        v.push(k);
    }
}

impl Access {
    pub fn any() -> Access {
        Access { acc: vec![ANY], wr: vec![ANY], uacc: vec![ANY], uwr: vec![ANY], mem: Vec::new() }
    }
    pub fn read(&mut self, k: u64) {
        add(&mut self.acc, k);
    }
    pub fn write(&mut self, k: u64) {
        add(&mut self.acc, k);
        add(&mut self.wr, k);
    }
    /// Through a UAV.
    pub fn uav(&mut self, k: u64, write: bool) {
        add(&mut self.acc, k);
        add(&mut self.uacc, k);
        if write {
            add(&mut self.wr, k);
            add(&mut self.uwr, k);
        }
    }
}

/// The held barriers and the UAV accesses since the last recorded UAV barrier. Goes from list to list
/// of one call with the SyncTail.
#[derive(Clone, PartialEq, Debug)]
pub struct State {
    /// Held barrier records (wire m4dx_cmd_barrier bytes), in recording order. In census mode they were
    /// recorded already; only the bookkeeping is kept.
    pub recs: Vec<Vec<u8>>,
    trans: Vec<u64>,
    uav: bool,
    dirty_acc: Vec<u64>,
    dirty_wr: Vec<u64>,
    /// (heap, resource) placed resources accessed since the last recorded NULL barrier; `mem_any`: unknown.
    mem: Vec<(u64, u64)>,
    mem_any: bool,
}

impl Default for State {
    /// A list whose start is not known (no SyncTail): earlier UAV accesses are unknown.
    fn default() -> State {
        State { recs: Vec::new(), trans: Vec::new(), uav: false, dirty_acc: vec![ANY], dirty_wr: vec![ANY], mem: Vec::new(), mem_any: true }
    }
}

impl State {
    /// The first list of an ExecuteCommandLists call: its barrier (or an idle queue) ordered all
    /// earlier work.
    pub fn fresh() -> State {
        State { recs: Vec::new(), trans: Vec::new(), uav: false, dirty_acc: Vec::new(), dirty_wr: Vec::new(), mem: Vec::new(), mem_any: false }
    }

    /// A barrier that can be held: a transition, or a UAV barrier. M4DX_DIAG_NEEDED_KINDS=t / u holds
    /// only transitions / only UAV barriers (bisecting).
    pub fn deferrable(resource: u64, before: u32, after: u32) -> bool {
        static K: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let k = K.get_or_init(|| std::env::var("M4DX_DIAG_NEEDED_KINDS").unwrap_or_else(|_| "tu".into()));
        if resource != 0 {
            k.contains('t')
        } else {
            before == 0x8 && after == 0x8 && k.contains('u')
        }
    }

    /// Holds a deferrable barrier. False: a UAV barrier with nothing to order (no UAV access since the
    /// last recorded one), which needs no recording at all.
    pub fn hold(&mut self, rec: &[u8], resource: u64) -> bool {
        if resource == 0 {
            if self.dirty_acc.is_empty() && self.dirty_wr.is_empty() && self.mem.is_empty() && !self.mem_any && !self.uav {
                crate::passlog::ev(|| "N0".to_string());
                return false;
            }
            self.uav = true;
        } else {
            add(&mut self.trans, resource);
        }
        crate::passlog::ev(|| format!("Nd {}", if resource == 0 { 'u' } else { 't' }));
        self.recs.push(rec.to_vec());
        true
    }

    pub fn held(&self) -> bool {
        !self.recs.is_empty()
    }

    /// Why command `a` needs the held barriers recorded first, or None.
    pub fn conflict(&self, a: &Access) -> Option<char> {
        if self.recs.is_empty() {
            return None;
        }
        if a.acc.contains(&ANY) {
            return Some('a');
        }
        if a.acc.iter().any(|k| self.trans.contains(k)) {
            return Some('t');
        }
        if self.uav {
            if self.dirty_acc.contains(&ANY) || self.dirty_wr.contains(&ANY) {
                return Some('d');
            }
            if a.acc.iter().any(|k| self.dirty_wr.contains(k)) || a.wr.iter().any(|k| self.dirty_acc.contains(k)) {
                return Some('u');
            }
            // Possibly an aliasing barrier: another resource of the same heap since the last one.
            if !a.mem.is_empty() && self.mem_any {
                return Some('m');
            }
            if a.mem.iter().any(|(h, r)| self.mem.iter().any(|(h2, r2)| h == h2 && r != r2)) {
                return Some('m');
            }
        }
        None
    }

    /// The held barriers, to record now (`why` for the passlog). A UAV barrier among them orders every
    /// UAV access so far.
    pub fn take(&mut self, why: char) -> Vec<Vec<u8>> {
        crate::passlog::ev(|| format!("Nf {why} {}", self.recs.len()));
        if self.uav {
            self.dirty_acc.clear();
            self.dirty_wr.clear();
            self.mem.clear();
            self.mem_any = false;
        }
        self.uav = false;
        self.trans.clear();
        std::mem::take(&mut self.recs)
    }

    /// Command `a` runs (after `conflict`/`take`): its UAV accesses wait for the next UAV barrier.
    pub fn note(&mut self, a: &Access) {
        for k in &a.uacc {
            add(&mut self.dirty_acc, *k);
        }
        for k in &a.uwr {
            add(&mut self.dirty_wr, *k);
        }
        for m in &a.mem {
            if !self.mem.contains(m) {
                self.mem.push(*m);
            }
        }
    }

    /// A barrier that orders everything (aliasing): no UAV access is left unordered.
    pub fn full(&mut self) {
        self.dirty_acc.clear();
        self.dirty_wr.clear();
        self.mem.clear();
        self.mem_any = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec() -> Vec<u8> {
        vec![0; 24]
    }

    #[test]
    fn uav_barrier_waits_for_conflicting_work_only() {
        let mut s = State::fresh();
        let mut w = Access::default();
        w.uav(1, true);
        s.note(&w);
        assert!(s.hold(&rec(), 0));
        // Independent work passes.
        let mut other = Access::default();
        other.uav(2, true);
        other.read(3);
        assert_eq!(s.conflict(&other), None);
        s.note(&other);
        // A reader of 1 (or 2: written after the barrier, still unordered against later work, so a
        // reader of 2 conflicts too: conservative, the barrier then orders both).
        let mut r = Access::default();
        r.read(1);
        assert_eq!(s.conflict(&r), Some('u'));
        assert_eq!(s.take('u').len(), 1);
        assert_eq!(s.conflict(&r), None);
        // Nothing accessed since: the next UAV barrier orders nothing.
        assert!(!s.hold(&rec(), 0));
    }

    #[test]
    fn transition_waits_for_its_resource() {
        let mut s = State::fresh();
        assert!(s.hold(&rec(), 7));
        let mut a = Access::default();
        a.write(8);
        assert_eq!(s.conflict(&a), None);
        let mut b = Access::default();
        b.read(7);
        assert_eq!(s.conflict(&b), Some('t'));
        assert_eq!(s.conflict(&Access::any()), Some('a'));
    }

    #[test]
    fn null_barrier_may_alias() {
        let mut s = State::fresh();
        let mut a = Access::default();
        a.write(1);
        a.mem.push((100, 1));
        s.note(&a);
        assert!(s.hold(&rec(), 0));
        // The same resource again: no aliasing.
        assert_eq!(s.conflict(&a), None);
        let mut b = Access::default();
        b.write(2);
        b.mem.push((100, 2));
        assert_eq!(s.conflict(&b), Some('m'));
    }

    #[test]
    fn unknown_start() {
        let mut s = State::default();
        assert!(s.hold(&rec(), 0));
        let mut a = Access::default();
        a.read(5);
        assert_eq!(s.conflict(&a), Some('d'));
    }

    #[test]
    fn promote_bits() {
        assert_eq!(promote(WHY_UAV_D | WHY_TR_D | WHY_INT, false), WHY_UAV_N | WHY_TR_N | WHY_INT);
        assert_eq!(promote(WHY_UAV_D, true), WHY_UAV_U);
        assert_eq!(why_d3d12(false, 1), WHY_TR_N);
    }
}
