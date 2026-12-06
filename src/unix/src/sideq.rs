// SPDX-License-Identifier: LGPL-3.0-or-later
//! M4DX_COMPUTE_SIDEQ=1 (queue mode, off by default): the direct queue's dispatches run on a second, internal
//! MTL4 queue of their own ("side queue"), synchronised with the queue's other work by shared-event waits.
//!
//! Metal 4 queue barriers act on the whole queue: a dispatch that waits for earlier fragment work (a
//! render -> compute dependency) also makes every later render pass that waits for Dispatch wait for that
//! fragment work. On a queue of its own the dispatch's waits don't hold back the main queue's work.
//!
//! The rule is a translation of every queue barrier M4DX would emit on one queue (research/compute_sideq.md):
//! - a side encoder whose pending barrier waits for any non-Dispatch stage, or any side encoder after a main
//!   encoder whose producer barrier includes Dispatch (or a full barrier, a main compute encoder, the start of
//!   an ExecuteCommandLists call), waits for all main work encoded before it: the main command buffer is
//!   committed there and the side queue waits for the main queue's timeline value;
//! - a main encoder whose consumer barrier waits for Dispatch, or that runs stages a side encoder's producer
//!   barrier covers, waits for all side work encoded before it: the open side command buffer is committed
//!   and the main queue waits for the side timeline before its next commit;
//! - the end of a call, ID3D12CommandQueue::Wait, splits that wait for the GPU: everything after waits for
//!   all side work (and Wait makes the side queue wait too).
//! Upload memory used by side work is not reused before the side work completed (`done_cap`).
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use objc2::Message;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::*;

use crate::device::{Device, Mtl};

/// M4DX_COMPUTE_SIDEQ=1. Read once.
/// M4DX_COMPUTE_SIDEQ=1, or =2 (only dispatches that need no wait for main-queue work move; the others stay on
/// the main queue). Read once.
pub fn on() -> bool {
    mode() != 0
}

fn mode() -> u8 {
    static V: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *V.get_or_init(|| match std::env::var("M4DX_COMPUTE_SIDEQ").as_deref() {
        Ok("1") => 1,
        Ok("2") => 2,
        _ => 0,
    })
}

/// =2: a dispatch that would have to wait for main-queue work stays there.
pub fn free_only() -> bool {
    mode() == 2
}

const RENDER: MTLStages =
    MTLStages::Vertex.union(MTLStages::Object).union(MTLStages::Mesh).union(MTLStages::Fragment).union(MTLStages::Tile);

pub struct SideQ {
    mtl: Mtl<ProtocolObject<dyn MTL4CommandQueue>>,
    timeline: Mtl<ProtocolObject<dyn MTLSharedEvent>>,
    main: Mtl<ProtocolObject<dyn MTL4CommandQueue>>,
    main_timeline: Mtl<ProtocolObject<dyn MTLSharedEvent>>,
    device: Arc<Device>,
    submitted: Arc<std::sync::atomic::AtomicU64>,
    st: Mutex<State>,
}

struct State {
    next: u64,
    allocs: Vec<(Mtl<ProtocolObject<dyn MTL4CommandAllocator>>, u64)>,
    /// The open side command buffer and the lowest main-timeline retire value of what it uses.
    open: Option<(Mtl<ProtocolObject<dyn MTL4CommandBuffer>>, u64)>,
    /// Side work (open or committed) the main queue hasn't waited for.
    dirty: bool,
    /// Stages of later main work that side producer barriers order after the side work.
    prod: MTLStages,
    /// The next side encoder waits for all main work encoded so far.
    need_main: bool,
    /// The queue has encoded render work: only then do its dispatches move (on a queue with only compute work,
    /// such as a D3D12 compute queue, a side queue adds commits and waits and nothing to overlap with).
    seen_render: bool,
    /// A main encoder began since the last main commit (all main work so far isn't committed yet).
    main_new: bool,
    /// The main timeline value the side queue last waited for.
    waited_main: u64,
    /// The side value the main queue waits for before its next commit / has waited for.
    main_wait: u64,
    main_waited: u64,
    /// Committed side work not known complete: (side value, lowest main retire value it uses).
    pending: VecDeque<(u64, u64)>,
}

impl Default for State {
    fn default() -> State {
        State {
            next: 0,
            allocs: Vec::new(),
            open: None,
            dirty: false,
            prod: MTLStages::empty(),
            need_main: false,
            main_new: false,
            seen_render: false,
            waited_main: 0,
            main_wait: 0,
            main_waited: 0,
            pending: VecDeque::new(),
        }
    }
}

thread_local! {
    static ACTIVE: RefCell<Option<Arc<SideQ>>> = const { RefCell::new(None) };
    /// The encoder being given barriers is a side encoder.
    static SIDE_ENC: Cell<bool> = const { Cell::new(false) };
}

impl SideQ {
    pub fn create(
        device: &Arc<Device>, main: &ProtocolObject<dyn MTL4CommandQueue>, main_timeline: &ProtocolObject<dyn MTLSharedEvent>,
    ) -> Option<SideQ> {
        let mtl = device.mtl.newMTL4CommandQueue()?;
        mtl.addResidencySet(&device.residency);
        let timeline = device.mtl.newSharedEvent()?;
        let submitted = device.register_timeline(&timeline);
        Some(SideQ {
            mtl: Mtl(mtl),
            timeline: Mtl(timeline),
            main: Mtl(main.retain()),
            main_timeline: Mtl(main_timeline.retain()),
            device: device.clone(),
            submitted,
            st: Mutex::new(State::default()),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Commits the open side command buffer, if any, and signals the side timeline after it.
    fn close(&self, st: &mut State) {
        let Some((cb, retire)) = st.open.take() else { return };
        crate::timestamps::end(&cb);
        // Encoding may have created resources (upload-ring chunks); they must be resident too.
        self.device.commit_residency();
        let mut ptrs = [NonNull::from(&*cb.0)];
        let opts = crate::queue::commit_options(1);
        unsafe { self.mtl.commit_count_options(NonNull::new(ptrs.as_mut_ptr()).unwrap(), 1, &opts) };
        crate::stats::count(crate::stats::COMMITS, 1);
        st.next += 1;
        self.mtl.signalEvent_value(ProtocolObject::from_ref(&*self.timeline.0), st.next);
        self.submitted.store(st.next, std::sync::atomic::Ordering::Release);
        st.pending.push_back((st.next, retire));
        crate::passlog::ev(|| format!("Xs c {}", st.next));
    }

    /// The main queue waits for all side work so far (committed now) before its next commit.
    fn main_waits(&self, st: &mut State) {
        if !st.dirty {
            return;
        }
        self.close(st);
        st.main_wait = st.next;
        st.dirty = false;
        st.prod = MTLStages::empty();
        crate::passlog::ev(|| format!("Xs m {}", st.next));
    }

    /// Called right before every main commit (Queue::commit_ended): the main wait asked for, if any.
    pub fn before_main_commit(&self) {
        let mut st = self.lock();
        st.main_new = false;
        if st.main_wait > st.main_waited {
            st.main_waited = st.main_wait;
            self.main.waitForEvent_value(ProtocolObject::from_ref(&*self.timeline.0), st.main_wait);
        }
    }

    /// The highest main timeline value upload memory may be reused at: below the retire values side work
    /// that may still run uses.
    pub fn done_cap(&self) -> u64 {
        let mut st = self.lock();
        let done = self.timeline.signaledValue();
        while st.pending.front().is_some_and(|(v, _)| *v <= done) {
            st.pending.pop_front();
        }
        let lo = st.pending.iter().map(|(_, r)| *r).chain(st.open.as_ref().map(|(_, r)| *r)).min();
        lo.map_or(u64::MAX, |r| r.saturating_sub(1))
    }

    /// ID3D12CommandQueue::Wait: the side queue waits too (its later work is after the Wait in D3D12).
    pub fn wait_event(&self, ev: &ProtocolObject<dyn MTLSharedEvent>, value: u64) {
        let mut st = self.lock();
        self.close(&mut st);
        self.mtl.waitForEvent_value(ProtocolObject::from_ref(ev), value);
    }
}

/// Starts side routing for the lists of one ExecuteCommandLists call encoded on this thread.
pub fn enter(q: &Arc<SideQ>) {
    {
        let mut st = q.lock();
        // The call's barrier: later dispatches wait for all earlier main work. Earlier side work was waited
        // for at the end of the previous call.
        st.need_main = true;
    }
    ACTIVE.with(|a| *a.borrow_mut() = Some(q.clone()));
}

/// The end of the call: the side work is committed, and the main queue's next commit waits for it. Returns
/// whether that wait is still to be issued: the caller then commits an empty command buffer behind it, since a
/// queue's signalEvent doesn't wait for an earlier waitForEvent with no commit after it (sideqtest S1 under
/// load), and Signal, Present and CPU fence waits on the main timeline must cover the side work.
pub fn finish() -> bool {
    with(|q, st| {
        q.main_waits(st);
        st.main_wait > st.main_waited
    })
    .unwrap_or(false)
}

/// Ends side routing on this thread (after `finish`, or on an error path: the next main commit waits then).
pub fn leave() {
    let Some(q) = ACTIVE.with(|a| a.borrow_mut().take()) else { return };
    SIDE_ENC.with(|c| c.set(false));
    let mut st = q.lock();
    q.main_waits(&mut st);
}

pub fn active() -> bool {
    on() && ACTIVE.with(|a| a.borrow().is_some())
}

/// Dispatches move to the side queue now (the queue has render work, `seen_render`).
pub fn routing() -> bool {
    with(|_, st| st.seen_render).unwrap_or(false)
}

fn with<R>(f: impl FnOnce(&SideQ, &mut State) -> R) -> Option<R> {
    if !on() {
        return None;
    }
    ACTIVE.with(|a| {
        let a = a.borrow();
        let q = a.as_ref()?;
        let mut st = q.lock();
        Some(f(q, &mut st))
    })
}

/// The encoder that the next barriers go to is (true) or isn't the side encoder.
pub fn set_side_enc(b: bool) {
    if on() {
        SIDE_ENC.with(|c| c.set(b));
    }
}

fn side_enc() -> bool {
    SIDE_ENC.with(|c| c.get())
}

/// A queue (consumer) barrier with these 'after' stages on the current encoder.
pub fn consumer(after: MTLStages) {
    if !on() || side_enc() {
        return;
    }
    with(|q, st| {
        if after.intersects(MTLStages::Dispatch) {
            q.main_waits(st);
        }
    });
}

/// A producer barrier at the end of the current encoder: later work in `before` waits for it.
pub fn producer(before: MTLStages) {
    if !on() {
        return;
    }
    let side = side_enc();
    with(|_, st| {
        if side {
            st.prod |= before & (RENDER | MTLStages::Blit);
        } else if before.intersects(MTLStages::Dispatch) {
            st.need_main = true;
        }
    });
}

/// A main encoder running `stages` begins.
pub fn main_encoder(stages: MTLStages) {
    if !on() || side_enc() {
        return;
    }
    with(|q, st| {
        st.main_new = true;
        st.seen_render |= stages.intersects(RENDER);
        if st.dirty && st.prod.intersects(stages) {
            q.main_waits(st);
        }
        if stages.intersects(MTLStages::Dispatch | MTLStages::Blit) {
            st.need_main = true;
        }
    });
}

/// Whether a side encoder whose pending barrier waits for `after` must first wait for the main work so far.
pub fn needs_main(after: MTLStages) -> bool {
    with(|_, st| st.need_main || !(after & !MTLStages::Dispatch).is_empty()).unwrap_or(false)
}

/// Main work was encoded since the last main commit: a side wait for all of it needs a commit first.
pub fn main_new() -> bool {
    with(|_, st| st.main_new).unwrap_or(true)
}

/// Whether the side queue still has to wait for main timeline value `v`.
pub fn wait_needed(v: u64) -> bool {
    with(|_, st| v > st.waited_main).unwrap_or(false)
}

/// The side queue waits for main timeline value `v` (everything encoded on main so far is committed).
pub fn side_waits_main(v: u64) {
    with(|q, st| {
        st.need_main = false;
        // Nothing new to wait for: the open command buffer goes on.
        if v > st.waited_main {
            q.close(st);
            st.waited_main = v;
            q.mtl.waitForEvent_value(ProtocolObject::from_ref(&*q.main_timeline.0), v);
            crate::passlog::ev(|| format!("Xs w {v}"));
        }
    });
}

/// The main queue's next commit waits for all side work so far (before a split that waits for the GPU).
pub fn sync_main() {
    with(|q, st| q.main_waits(st));
}

/// A point every queued GPU operation is ordered around (timestamp and other non-occlusion queries): later
/// main work waits for the side work so far, and the next side encoder for the main work so far.
pub fn order_point() {
    with(|q, st| {
        q.main_waits(st);
        st.need_main = true;
        // The query itself is main work encoded after the last commit.
        st.main_new = true;
    });
}

/// The open side command buffer (begun if needed); `retire` is the main timeline value upload memory
/// allocated for it retires at.
pub fn side_cb(retire: u64) -> Option<Retained<ProtocolObject<dyn MTL4CommandBuffer>>> {
    with(|q, st| {
        st.dirty = true;
        if let Some((cb, r)) = &mut st.open {
            *r = (*r).min(retire);
            return Some(cb.0.clone());
        }
        q.device.commit_residency();
        let done = q.timeline.signaledValue();
        let idx = match st.allocs.iter().position(|(_, r)| *r <= done) {
            Some(i) => i,
            None => {
                st.allocs.push((Mtl(q.device.mtl.newCommandAllocator()?), 0));
                st.allocs.len() - 1
            }
        };
        let alloc = &st.allocs[idx].0;
        alloc.reset();
        let cb = q.device.mtl.newCommandBuffer()?;
        cb.beginCommandBufferWithAllocator(alloc);
        crate::timestamps::begin(&cb);
        st.allocs[idx].1 = st.next + 1;
        st.open = Some((Mtl(cb.clone()), retire));
        Some(cb)
    })
    .flatten()
}
