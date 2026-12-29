// SPDX-License-Identifier: LGPL-3.0-or-later
//! `M4DX_WAIT_GATE` (needs M4DX_ENCODE_ASYNC=queue, the default). `auto`, the default: off until the game calls a Wait that only
//! the CPU can end (`arm`: with everything called before it on that queue encoded, its value is neither reached nor signalled
//! by GPU work); that Wait and all later ones are gated. `1`: gated from the start, `0`: never.
//!
//! Why not from the start: HZD and Satisfactory never call such a Wait, so the gate has nothing to hold there (0 held in 24
//! runs, 27-28 Dec 2026, M2 Pro) and only moves every Wait to the queue's thread. Hellblade calls about 90 a second.
//!
//! Gated: ID3D12CommandQueue::Wait goes to the
//! queue's thread like Signal and ExecuteCommandLists, which holds it (and everything queued after it) on the CPU until
//! the GPU can get past it without the CPU's help, and only then encodes the GPU wait.
//!
//! Why: a GPU wait for a value the CPU signals later stalls the queue long after the signal (Hellblade with AMD ids, whose
//! async compute path waits on a CPU-signalled fence before each direct submit: a 0.5-1 ms idle gap in 71 % of frames),
//! and Metal 4 drops a queue wait that hasn't resolved after ~4 s without an error (research/gpu_wait_contention.md).
//!
//! When a Wait goes to the GPU:
//! - the fence has the value, or a GPU signal of it is encoded on the shared event;
//! - the queue that owns the fence's GPU event was asked to signal the value on it, and no unresolved Wait is
//!   queued on that queue ahead of that Signal. A Wait is unresolved until one of these two rules holds for it, so
//!   queues that only wait for each other's Signals (Satisfactory's async compute, both ways each frame) resolve at the
//!   calls, and a Signal behind a Wait only the CPU can end doesn't let anything go to the GPU before it;
//! - a rewind replaced the event the Wait was called on: it goes on the old event, as without the gate;
//! - an app thread has been blocked on the hold for `drain_grace`, waiting for this queue's thread (a synchronous
//!   Present, a queue release, a Signal with a lower value): that thread may be the one that signals the value next.
//!
//! `auto` and `1` do the above: it holds a Wait only the CPU can end, and lets one on another queue's work go. For A/B runs, `=owner` lets a Wait go on any promise of the owner's, whatever is queued
//! ahead of it, and `=hold` on none (every Wait whose value isn't reached or encoded is held).
//!
//! Measured before the second rule asked for more than the owner's thread not holding a Wait at that moment (M2 Pro, macOS
//! 27.2.1, 2026-12-20, Hellblade standing still, gate off -> on, p99 ms / 1 % low fps): releasing on any promise 14.7/62.9 ->
//! 19.8/48.2; not while the owner's thread holds 16.1/58.7 -> 20.2/46.5 and 15.7/60.9 -> 19.6/49.1 (no better); never on a
//! promise 16.2/57.6 -> 15.1/60.5, but that cost Satisfactory 15 %. Whether the rule as it is now keeps Hellblade's tail
//! isn't measured: that Waits queued ahead of the promised Signal are the cause is a hypothesis (gate_* in M4DX_STATS).
//!
//! Lock order: a queue's op queue, then `GATE`, then a fence.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use objc2::runtime::ProtocolObject;
use objc2_metal::*;

use crate::device::{Fence, Mtl};
use crate::stats;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Release {
    /// On the owner's promise once nothing unresolved is queued ahead of it (`=1`).
    Clear,
    /// On any promise of the owner's (`=owner`).
    Any,
    /// Never on a promise (`=hold`).
    Never,
}

/// The rule, and whether it holds from the start (else from the first Wait only the CPU can end).
fn parse(v: Option<&str>) -> Option<(Release, bool)> {
    match v.map(str::trim) {
        Some("0") => None,
        Some("owner") => Some((Release::Any, true)),
        Some("hold") => Some((Release::Never, true)),
        Some("1") => Some((Release::Clear, true)),
        _ => Some((Release::Clear, false)),
    }
}

/// `M4DX_WAIT_GATE`. Read once.
fn setting() -> Option<(Release, bool)> {
    static V: OnceLock<Option<(Release, bool)>> = OnceLock::new();
    *V.get_or_init(|| parse(std::env::var("M4DX_WAIT_GATE").ok().as_deref()))
}

fn mode() -> Option<Release> {
    setting().map(|s| s.0)
}

/// Whether Waits are or may become gated: Signals are numbered and wake held Waits.
pub(crate) fn on() -> bool {
    setting().is_some()
}

/// Whether every Wait that reaches the GPU is ended by GPU work, save the ones in `UNGATED`: a Wait for another queue's Signal then
/// ends too. Not with `owner` (it doesn't look at what is queued ahead of that Signal), nor without the queues' threads.
pub(crate) fn proves() -> bool {
    rests_on_proof(mode()) && crate::encode_pool::deferred_submit()
}

fn rests_on_proof(rel: Option<Release>) -> bool {
    matches!(rel, Some(Release::Clear | Release::Never))
}

static ARMED: AtomicBool = AtomicBool::new(false);

/// Whether a Wait called now is gated.
pub(crate) fn active() -> bool {
    setting().is_some_and(|s| s.1) || ARMED.load(Ordering::Acquire)
}

/// A Wait that no Signal called on a queue so far ends (`called`: one of at least its value isn't encoded yet).
fn only_cpu<E>(l: &Look<E>, called: bool) -> bool {
    !l.reached && !l.replaced && !l.encoded && l.promise.is_none() && !called
}

/// `auto`, not active yet: whether this Wait, with everything called before it on its queue encoded, starts the gate. It never
/// stops again: a game that does this does it all the time, and a Wait on the caller's thread would have to get past the held ones.
/// Waits before it need no entry in `GATE`: each was reached or had its Signal called.
pub(crate) fn arm(f: &Fence, ev: &ProtocolObject<dyn MTLSharedEvent>, value: u64) -> bool {
    if !on() || !only_cpu(&f.gate_look(ev, value), f.signal_called(value)) {
        return false;
    }
    if !ARMED.swap(true, Ordering::AcqRel) {
        eprintln!("m4dx: this game's queues wait for the CPU: such Waits are held on the queue's thread from now on (M4DX_WAIT_GATE)");
    }
    true
}

/// How long an app thread waits for a queue's thread to finish before that thread stops holding Waits. Holds that end by
/// themselves are far shorter (Hellblade: ~30 us each); without this, Wait, Present and then the CPU Signal on one app
/// thread would never get past the Present. `=hold` keeps Waits for whole GPU passes, so more there.
fn drain_grace() -> Duration {
    Duration::from_millis(if mode() == Some(Release::Never) { 100 } else { 5 })
}

/// The Signal calls and Waits of all queues, numbered in call order. 0: a Signal that has been encoded.
pub(crate) fn next_seq() -> u64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// What a fence says about a Wait on it (`Fence::gate_look`).
pub(crate) struct Look<E> {
    /// The event the Wait was called on has the value.
    pub reached: bool,
    /// A rewind replaced that event.
    pub replaced: bool,
    /// A GPU signal of the value is encoded on it.
    pub encoded: bool,
    /// The first Signal promised on the fence's GPU event that covers the value.
    pub promise: Option<Promise<E>>,
}

pub(crate) struct Promise<E> {
    /// The queue that signals it (address), and the Signal's number.
    pub owner: usize,
    pub seq: u64,
    pub ev: E,
}

/// How a Wait goes to the GPU.
#[derive(Clone, PartialEq, Debug)]
pub(crate) enum Go<E> {
    /// The value is reached.
    Reached,
    /// On the shared event: a GPU signal of the value is encoded on it. Not on the GPU event, whose first promise of at
    /// least the value may be a later Signal.
    Encoded,
    /// On the GPU event of the queue `owner`, for its Signal `seq`.
    Gpu { ev: E, owner: usize, seq: u64 },
    /// As without the gate (a replaced event, or an app thread blocked on this queue).
    Ungated,
}

struct Waiting<F, E> {
    seq: u64,
    on: F,
    /// Set once: a Wait stays resolved, whatever the CPU does to the fence afterwards.
    go: Option<Go<E>>,
}

struct QueueWaits<F, E> {
    queue: usize,
    /// Called and not yet past the queue's thread, in order. The resolved ones come first.
    waits: VecDeque<Waiting<F, E>>,
    /// The queue's thread holds the first one.
    holding: bool,
}

/// Every queue's Waits, over any fence type `F` and GPU event type `E` (the tests use plain numbers).
struct Waits<F, E> {
    queues: Vec<QueueWaits<F, E>>,
}

/// Why a promise didn't let a Wait go (stats).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Refused {
    /// The owner's thread was holding a Wait.
    Holding,
    /// It wasn't, but an unresolved Wait was queued ahead of the promised Signal.
    Ahead,
}

impl<F, E: Clone> Waits<F, E> {
    const fn new() -> Self {
        Waits { queues: Vec::new() }
    }

    fn add(&mut self, queue: usize, seq: u64, on: F) {
        let w = Waiting { seq, on, go: None };
        match self.queues.iter_mut().find(|q| q.queue == queue) {
            Some(q) => q.waits.push_back(w),
            None => self.queues.push(QueueWaits { queue, waits: VecDeque::from([w]), holding: false }),
        }
    }

    fn unresolved_before(&self, queue: usize, seq: u64) -> bool {
        self.queues.iter().filter(|q| q.queue == queue).flat_map(|q| &q.waits).find(|w| w.go.is_none()).is_some_and(|w| w.seq < seq)
    }

    fn judge(&self, rel: Release, queue: usize, wait: u64, l: Look<E>) -> Option<Go<E>> {
        if l.reached {
            return Some(Go::Reached);
        }
        if l.replaced {
            return None;
        }
        if let Some(p) = l.promise.filter(|_| rel != Release::Never) {
            // The queue's own promises count if called before the Wait: the others it only reaches past it (vkd3d
            // test_fence_ping_pong_deadlock_stress deadlocked on its own GPU event).
            let ok = if p.owner == queue { p.seq < wait } else { rel == Release::Any || !self.unresolved_before(p.owner, p.seq) };
            if ok {
                return Some(Go::Gpu { ev: p.ev, owner: p.owner, seq: p.seq });
            }
        }
        l.encoded.then_some(Go::Encoded)
    }

    /// Resolves what can be, on all queues, until nothing changes. Queues that wait for each other in a cycle stay
    /// unresolved (only the CPU can end that).
    fn advance(&mut self, rel: Release, look: &impl Fn(&F) -> Look<E>) {
        loop {
            let mut changed = false;
            for i in 0..self.queues.len() {
                while let Some(k) = self.queues[i].waits.iter().position(|w| w.go.is_none()) {
                    let w = &self.queues[i].waits[k];
                    let Some(go) = self.judge(rel, self.queues[i].queue, w.seq, look(&w.on)) else { break };
                    self.queues[i].waits[k].go = Some(go);
                    changed = true;
                }
            }
            if !changed {
                return;
            }
        }
    }

    /// The first Wait of `queue`, whose thread has got to it: how it goes to the GPU, or None while it is held.
    fn first(&mut self, rel: Release, queue: usize, look: &impl Fn(&F) -> Look<E>) -> Option<Go<E>> {
        self.advance(rel, look);
        let w = self.queues.iter().find(|q| q.queue == queue)?.waits.front()?;
        let l = look(&w.on);
        if l.reached {
            return Some(Go::Reached);
        }
        w.go.clone().or_else(|| l.replaced.then_some(Go::Ungated))
    }

    fn refused(&self, queue: usize, look: &impl Fn(&F) -> Look<E>) -> Option<Refused> {
        let w = self.queues.iter().find(|q| q.queue == queue)?.waits.front()?;
        let p = look(&w.on).promise.filter(|p| p.owner != queue)?;
        let holding = self.queues.iter().any(|q| q.queue == p.owner && q.holding);
        Some(if holding { Refused::Holding } else { Refused::Ahead })
    }

    fn hold(&mut self, queue: usize) {
        if let Some(q) = self.queues.iter_mut().find(|q| q.queue == queue) {
            q.holding = true;
        }
    }

    /// The first Wait of `queue` goes to the GPU. Whether that may resolve others (it wasn't resolved itself).
    fn pass(&mut self, queue: usize) -> bool {
        let Some(i) = self.queues.iter().position(|q| q.queue == queue) else { return false };
        let q = &mut self.queues[i];
        q.holding = false;
        let w = q.waits.pop_front();
        if q.waits.is_empty() {
            self.queues.swap_remove(i);
        }
        w.is_some_and(|w| w.go.is_none())
    }
}

/// ID3D12CommandQueue::Wait for `value` on the event the fence had at the call.
struct Target {
    f: Arc<Fence>,
    ev: Mtl<ProtocolObject<dyn MTLSharedEvent>>,
    value: u64,
}

type GpuEv = Mtl<ProtocolObject<dyn MTLEvent>>;

static GATE: Mutex<Waits<Target, GpuEv>> = Mutex::new(Waits::new());

fn gate() -> std::sync::MutexGuard<'static, Waits<Target, GpuEv>> {
    GATE.lock().unwrap_or_else(|e| e.into_inner())
}

fn look(t: &Target) -> Look<GpuEv> {
    t.f.gate_look(&t.ev, t.value)
}

/// `queue` was asked to Wait: call with its op queue locked, so Waits and Signals are numbered in the order they run.
pub(crate) fn queued(queue: usize, f: &Arc<Fence>, ev: &Mtl<ProtocolObject<dyn MTLSharedEvent>>, value: u64) {
    gate().add(queue, next_seq(), Target { f: f.clone(), ev: Mtl(ev.0.clone()), value });
}

/// Waits that went to the GPU as `Go::Ungated` and may not be over: nobody knows what ends them.
struct Open(Vec<(Mtl<ProtocolObject<dyn MTLSharedEvent>>, u64)>);

impl Open {
    fn add(&mut self, ev: &ProtocolObject<dyn MTLSharedEvent>, value: u64) {
        self.any(); // drops the ones that are over
        self.0.push((Mtl(objc2::Message::retain(ev)), value));
    }

    fn any(&mut self) -> bool {
        self.0.retain(|(ev, v)| ev.signaledValue() < *v);
        !self.0.is_empty()
    }
}

static UNGATED: Mutex<Open> = Mutex::new(Open(Vec::new()));

/// Whether a Wait that went out ungated, on any queue, isn't over: Signals behind it, and so Waits for them, may be stuck.
pub(crate) fn ungated_open() -> bool {
    UNGATED.lock().unwrap_or_else(|e| e.into_inner()).any()
}

/// M4DX_STATS: Waits that went to an owner's Signal it hadn't encoded yet, (owner, Signal number), the last few.
static RELEASED: Mutex<VecDeque<(usize, u64)>> = Mutex::new(VecDeque::new());

/// On `queue`'s thread, which has got to its next Wait, for `value` on `ev`: blocks until the Wait can go to the GPU
/// (the rules above). `drained`: how long an app thread has been waiting for this queue's thread.
pub(crate) fn wait(queue: usize, ev: &ProtocolObject<dyn MTLSharedEvent>, value: u64, drained: impl Fn() -> Option<Duration>) -> Go<GpuEv> {
    wait_mode(mode().unwrap_or(Release::Clear), queue, ev, value, drained)
}

fn wait_mode(rel: Release, queue: usize, ev: &ProtocolObject<dyn MTLSharedEvent>, value: u64, drained: impl Fn() -> Option<Duration>) -> Go<GpuEv> {
    let t = Instant::now();
    let grace = drain_grace();
    let mut held = false;
    let mut late = false;
    let mut warned = false;
    let go = loop {
        // Read before looking: a change after the look ends the wait below.
        let seq = crate::device::gate_seq();
        let mut g = gate();
        if let Some(go) = g.first(rel, queue, &look) {
            break go;
        }
        if !held {
            if stats::enabled() {
                match g.refused(queue, &look) {
                    Some(Refused::Holding) => stats::count(stats::GATE_REFUSED_HOLDING, 1),
                    Some(Refused::Ahead) => stats::count(stats::GATE_REFUSED_AHEAD, 1),
                    None => {}
                }
                let wait = g.queues.iter().find(|q| q.queue == queue).and_then(|q| q.waits.front()).map_or(0, |w| w.seq);
                let mut r = RELEASED.lock().unwrap_or_else(|e| e.into_inner());
                // Signals before this Wait are encoded.
                r.retain(|&(q, s)| q != queue || s > wait);
                late = r.iter().any(|&(q, _)| q == queue);
            }
            g.hold(queue);
            held = true;
            drop(g);
            crate::device::gate_watch(ev, value);
        } else {
            drop(g);
        }
        let mut slice = Duration::from_millis(100);
        // Not the time the drain spent on earlier ops: the hold itself may be about to end.
        if let Some(d) = drained().map(|d| d.min(t.elapsed())) {
            if d >= grace {
                stats::count(stats::GATE_YIELDED, 1);
                break Go::Ungated;
            }
            slice = slice.min(grace - d);
        }
        if !warned && t.elapsed() > Duration::from_secs(3) {
            warned = true;
            eprintln!("m4dx: queue Wait for fence value {value} held on the CPU for over 3 s (the fence is at {})", ev.signaledValue());
        }
        crate::device::gate_wait_change(seq, slice);
    };
    // Before `pass`, which lets other queues' Waits go to the Signals behind this one.
    if matches!(go, Go::Ungated) {
        UNGATED.lock().unwrap_or_else(|e| e.into_inner()).add(ev, value);
    }
    let wake = gate().pass(queue);
    if wake {
        crate::device::gate_wake();
    }
    if held {
        let ns = t.elapsed().as_nanos() as u64;
        stats::add_time(stats::WAIT_GATED, ns);
        if late {
            stats::add_time(stats::GATE_LATE_HOLD, ns);
        }
    }
    if stats::enabled() {
        match &go {
            Go::Reached if !held => stats::count(stats::GATE_REACHED, 1),
            Go::Encoded if !held => stats::count(stats::GATE_ENCODED, 1),
            Go::Gpu { owner, seq, .. } => {
                stats::count(stats::GATE_RELEASED, 1);
                if *owner != queue && *seq != 0 {
                    let mut r = RELEASED.lock().unwrap_or_else(|e| e.into_inner());
                    if r.len() == 64 {
                        r.pop_front();
                    }
                    r.push_back((*owner, *seq));
                }
            }
            _ => {}
        }
    }
    go
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2::rc::Retained;

    /// Fences as numbers: a Wait is (fence, value), a GPU event its fence's index.
    #[derive(Default)]
    struct Sim {
        fences: Vec<SimFence>,
        waits: Option<Waits<(usize, u64), usize>>,
        seq: u64,
    }

    #[derive(Default, Clone)]
    struct SimFence {
        value: u64,
        owner: usize,
        promised: Vec<(u64, u64)>,
        replaced: bool,
    }

    impl Sim {
        fn new(fences: usize) -> Sim {
            Sim { fences: vec![SimFence::default(); fences], waits: Some(Waits::new()), seq: 0 }
        }

        fn wait(&mut self, queue: usize, fence: usize, value: u64) {
            self.seq += 1;
            let s = self.seq;
            self.waits.as_mut().unwrap().add(queue, s, (fence, value));
        }

        fn signal(&mut self, queue: usize, fence: usize, value: u64) -> u64 {
            self.seq += 1;
            self.fences[fence].owner = queue;
            self.fences[fence].promised.push((value, self.seq));
            self.seq
        }

        fn first(&mut self, rel: Release, queue: usize) -> Option<Go<usize>> {
            let mut w = self.waits.take().unwrap();
            let r = w.first(rel, queue, &|&(f, v)| self.look(f, v));
            self.waits = Some(w);
            r
        }

        fn refused(&self, queue: usize) -> Option<Refused> {
            self.waits.as_ref().unwrap().refused(queue, &|&(f, v)| self.look(f, v))
        }

        fn look(&self, fence: usize, value: u64) -> Look<usize> {
            let f = &self.fences[fence];
            let promise = f.promised.iter().find(|p| p.0 >= value).map(|&(_, seq)| Promise { owner: f.owner, seq, ev: fence });
            Look { reached: f.value >= value, replaced: f.replaced, encoded: false, promise }
        }

        fn pass(&mut self, queue: usize) -> bool {
            self.waits.as_mut().unwrap().pass(queue)
        }
    }

    const CPU: usize = 0; // a fence only the CPU signals
    const F: usize = 1;
    const G: usize = 2;
    const DIRECT: usize = 10;
    const COMPUTE: usize = 11;

    #[test]
    fn modes() {
        assert_eq!(parse(None), Some((Release::Clear, false)));
        assert_eq!(parse(Some("0")), None);
        assert_eq!(parse(Some("")), Some((Release::Clear, false)));
        assert_eq!(parse(Some("auto")), Some((Release::Clear, false)));
        assert_eq!(parse(Some(" 1 ")), Some((Release::Clear, true)));
        assert_eq!(parse(Some("owner")), Some((Release::Any, true)));
        assert_eq!(parse(Some("hold")), Some((Release::Never, true)));
    }

    /// Early presents (M4DX_PRESENT_QUEUE=auto) rely on what the gate knows, so not without it, and not on `owner`.
    #[test]
    fn what_proves() {
        let p = |v| rests_on_proof(parse(Some(v)).map(|s| s.0));
        assert_eq!(["auto", "1", "hold", "owner", "0"].map(p), [true, true, true, false, false]);
    }

    /// `auto` starts on a Wait nobody but the CPU can end, and on no other.
    #[test]
    fn what_starts_auto() {
        let l = |reached, replaced, encoded, promised: bool| Look { reached, replaced, encoded, promise: promised.then_some(Promise { owner: 1, seq: 1, ev: 0usize }) };
        assert!(only_cpu(&l(false, false, false, false), false));
        assert!(!only_cpu(&l(false, false, false, false), true), "a Signal called, not encoded, on a fence without a GPU event");
        for i in 0..4 {
            assert!(!only_cpu(&l(i == 0, i == 1, i == 2, i == 3), false), "{i}");
        }
    }

    /// Hellblade's shape. The direct queue's thread is still encoding and holds nothing yet.
    #[test]
    fn a_cpu_wait_queued_ahead_of_the_signal_refuses_it() {
        let mut s = Sim::new(3);
        s.wait(DIRECT, CPU, 1);
        let sig = s.signal(DIRECT, F, 1);
        s.wait(COMPUTE, F, 1);
        assert_eq!(s.first(Release::Clear, COMPUTE), None);
        assert_eq!(s.refused(COMPUTE), Some(Refused::Ahead));
        assert_eq!(s.first(Release::Any, COMPUTE), Some(Go::Gpu { ev: F, owner: DIRECT, seq: sig }), "=owner is the old rule");

        let mut s = Sim::new(3);
        s.wait(DIRECT, CPU, 1);
        let sig = s.signal(DIRECT, F, 1);
        s.wait(COMPUTE, F, 1);
        assert_eq!(s.first(Release::Clear, DIRECT), None);
        s.waits.as_mut().unwrap().hold(DIRECT);
        assert_eq!(s.refused(COMPUTE), Some(Refused::Holding));
        // The value is there; the direct queue's thread hasn't even run yet.
        s.fences[CPU].value = 1;
        assert_eq!(s.first(Release::Clear, COMPUTE), Some(Go::Gpu { ev: F, owner: DIRECT, seq: sig }));
        assert_eq!(s.first(Release::Never, COMPUTE), Some(Go::Gpu { ev: F, owner: DIRECT, seq: sig }), "stays resolved");
    }

    /// Satisfactory's shape: nothing has run on either queue's thread, and everything can go.
    #[test]
    fn queues_waiting_for_each_other_every_frame_are_released_at_the_calls() {
        let mut s = Sim::new(3);
        for f in 1..=2000 {
            s.signal(DIRECT, F, f);
            s.wait(COMPUTE, F, f);
            s.signal(COMPUTE, G, f);
            s.wait(DIRECT, G, f);
        }
        for f in 1..=2000 {
            for (q, e) in [(COMPUTE, F), (DIRECT, G)] {
                assert!(matches!(s.first(Release::Clear, q), Some(Go::Gpu { ev, .. }) if ev == e), "frame {f}");
                assert!(!s.pass(q));
            }
        }
        assert!(s.waits.unwrap().queues.is_empty());
    }

    #[test]
    fn a_cycle_is_held_until_the_cpu_ends_it() {
        const THIRD: usize = 12;
        let mut s = Sim::new(4);
        s.wait(DIRECT, G, 1);
        s.signal(DIRECT, F, 1);
        s.wait(COMPUTE, F, 1);
        s.signal(COMPUTE, 3, 1);
        s.wait(THIRD, 3, 1);
        s.signal(THIRD, G, 1);
        for q in [DIRECT, COMPUTE, THIRD] {
            assert_eq!(s.first(Release::Clear, q), None);
        }
        s.fences[G].value = 1;
        for q in [COMPUTE, THIRD] {
            assert!(matches!(s.first(Release::Clear, q), Some(Go::Gpu { .. })));
        }
        assert_eq!(s.first(Release::Clear, DIRECT), Some(Go::Reached));
    }

    #[test]
    fn own_signals_count_only_if_called_before() {
        let mut s = Sim::new(2);
        s.wait(DIRECT, F, 1);
        s.signal(DIRECT, F, 1);
        assert_eq!(s.first(Release::Clear, DIRECT), None);
        assert_eq!(s.first(Release::Any, DIRECT), None);
        let mut s = Sim::new(2);
        s.signal(DIRECT, F, 1);
        s.wait(DIRECT, F, 1);
        assert!(matches!(s.first(Release::Clear, DIRECT), Some(Go::Gpu { owner: DIRECT, .. })));
    }

    /// A replaced event's Wait goes to the GPU unresolved; the thread is past it, so what is behind it can follow.
    #[test]
    fn passing_an_unresolved_wait_resolves_the_ones_behind() {
        let mut s = Sim::new(2);
        s.wait(DIRECT, CPU, 1);
        s.signal(DIRECT, F, 1);
        s.wait(COMPUTE, F, 1);
        s.fences[CPU].replaced = true;
        assert_eq!(s.first(Release::Clear, COMPUTE), None);
        assert_eq!(s.first(Release::Clear, DIRECT), Some(Go::Ungated));
        assert!(s.pass(DIRECT), "wakes the others");
        assert!(matches!(s.first(Release::Clear, COMPUTE), Some(Go::Gpu { .. })));
    }

    fn fence(initial: u64) -> (Arc<Fence>, Retained<ProtocolObject<dyn MTLDevice>>) {
        let d = MTLCreateSystemDefaultDevice().expect("Metal device");
        (Arc::new(Fence::with_mtl(&d, initial).unwrap()), d)
    }

    #[test]
    fn a_held_wait_wakes_with_the_cpu_signal() {
        let (f, _d) = fence(0);
        let mut slow = 0;
        for v in 1..=100 {
            let ev = Mtl(f.event());
            queued(100, &f, &ev, v);
            let (tx, rx) = std::sync::mpsc::channel();
            let h = std::thread::spawn(move || {
                tx.send(()).unwrap();
                let go = wait_mode(Release::Clear, 100, &ev.0, v, || None);
                (matches!(go, Go::Reached), Instant::now())
            });
            rx.recv().unwrap();
            // From before the thread looks to after it sleeps.
            std::thread::sleep(Duration::from_micros(v * 7));
            let t = Instant::now();
            f.cpu_signal(v);
            let (reached, end) = h.join().unwrap();
            assert!(reached);
            slow += (end.saturating_duration_since(t) > Duration::from_millis(80)) as u32;
        }
        // A lost wake-up costs the wait's 100 ms time-out.
        assert!(slow < 3, "{slow} of 100 slept through their signal");
    }

    /// Wait, Present, CPU Signal on one app thread: the Present drains the queue whose thread holds the Wait.
    #[test]
    fn a_blocked_app_thread_ends_the_hold() {
        let (f, _d) = fence(0);
        let ev = Mtl(f.event());
        queued(101, &f, &ev, 1);
        let t = Instant::now();
        let go = wait_mode(Release::Clear, 101, &ev.0, 1, || Some(t.elapsed()));
        assert!(matches!(go, Go::Ungated) && t.elapsed() >= drain_grace());
        let noted = || UNGATED.lock().unwrap().0.iter().any(|(e, v)| std::ptr::eq(&**e, &*ev.0) && *v == 1);
        assert!(noted() && ungated_open());
        ev.0.setSignaledValue(1);
        ungated_open();
        assert!(!noted(), "over");
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    /// A CPU Signal between two queue Signals starts a new GPU event, whose first promise is the later one.
    #[test]
    fn an_encoded_signal_wins_over_a_later_promise() {
        let (f, d) = fence(0);
        let ev = d.newSharedEvent().unwrap();
        let tl = crate::gpuevent::Timeline::new(&ev);
        f.begin_gpu_signal(5, &tl, 1, false);
        f.cpu_signal(2);
        f.gpu_promise(8, 7);
        let l = f.gate_look(&f.event(), 5);
        assert!(l.encoded && l.promise.is_none());
        let l = f.gate_look(&f.event(), 8);
        assert!(!l.encoded && l.promise.is_some_and(|p| p.owner == 7 && p.seq != 0));
        f.gpu_signal_events(8, None, 7);
        assert!(f.gate_look(&f.event(), 8).promise.is_some_and(|p| p.seq == 0));
    }
}
