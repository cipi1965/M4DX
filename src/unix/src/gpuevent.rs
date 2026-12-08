// SPDX-License-Identifier: LGPL-3.0-or-later
//! `M4DX_GPU_EVENT` (on by default since 2026-12-07, NOTES.md; `=0` restores the old path): no
//! `MTLSharedEvent` signals on the app's queues in steady state.
//!
//! On Apple8 (M2 Pro) every `MTLSharedEvent` signal a queue encodes idles the GPU for 10-23 µs, and a queue
//! wait on a shared event whose value was signalled just before costs ~30 µs; a non-shared `MTLEvent`
//! signal or wait costs ~0 (research/m3vm4_copyts.md §3). Without the flag M4DX signals a shared event
//! twice over: the queue timeline after every commit, and the app fence's event at every
//! ID3D12CommandQueue::Signal (hzd4: ~28 + ~22 per frame).
//!
//! With the flag:
//! - **Queue timeline:** not signalled. What the CPU needs from it (allocator, upload-ring and encode-context
//!   reuse, the ExecuteCommandLists idle skip, deferred releases, `wait_idle`, timestamp jobs) comes from
//!   the commit feedback handlers instead: `Timeline` keeps the highest value below which every commit
//!   has completed (commits may complete out of order on an MTL4 queue, so it waits for the gaps).
//! - **Fence Signal on the GPU:** a signal of the fence's non-shared `MTLEvent` (its "GPU event", for
//!   queue Waits), and a forward: when the queue's timeline reaches the commit the Signal follows, the
//!   CPU sets the fence's shared event to the value (`Timeline::forward`). Every CPU observer of the
//!   fence (GetCompletedValue, SetEventOnCompletion, Wait, the replayer) keeps reading the shared event,
//!   and the timestamp jobs of those commits have run by then (they run in the same feedback handlers,
//!   before the forward).
//! - **Fence Wait on the GPU:** on the GPU event when a GPU signal of at least the value has been issued
//!   on it (promised: the queue's thread will encode it); otherwise on the shared event as before (a value
//!   the CPU may signal, or one no Signal has asked for yet): the forward then releases the wait.
//! - A Signal right after a queue Wait (no commit between) commits an empty command buffer first, so the
//!   forward's commit comes after the wait.
//!
//! Off (`M4DX_GPU_EVENT=0`), nothing here runs and the queue and fence code paths are the pre-default ones.
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::*;

use crate::device::Mtl;

/// `M4DX_GPU_EVENT`: on unless `=0`. Read once.
pub fn on() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| !std::env::var("M4DX_GPU_EVENT").is_ok_and(|v| v.trim() == "0"))
}

/// A fence's shared state, set to a value once a queue's timeline reaches a commit (crate::device).
pub type FenceTarget = Arc<Mutex<crate::device::FenceState>>;

/// A queue's GPU timeline as the CPU sees it: value N once the Nth commit (and every earlier one) completed.
/// Off: the queue's shared timeline event. On: the commit feedback handlers (`complete`).
pub struct Timeline {
    ev: Mtl<ProtocolObject<dyn MTLSharedEvent>>,
    done: AtomicU64,
    /// `done` once the forwards up to it have landed (what `wait` waits for).
    landed: AtomicU64,
    st: Mutex<TimelineState>,
    cv: Condvar,
}

#[derive(Default)]
struct TimelineState {
    /// Completed commits above `done` (one below them hasn't reported yet).
    above: BTreeSet<u64>,
    /// Fence values to forward once `done` reaches the first element, in registration order.
    fwd: std::collections::VecDeque<(u64, FenceTarget, u64)>,
}

impl Timeline {
    pub fn new(ev: &Retained<ProtocolObject<dyn MTLSharedEvent>>) -> Arc<Timeline> {
        Arc::new(Timeline { ev: Mtl(ev.clone()), done: AtomicU64::new(0), landed: AtomicU64::new(0), st: Mutex::new(TimelineState::default()), cv: Condvar::new() })
    }

    /// The value below which every commit has completed.
    pub fn value(&self) -> u64 {
        if on() { self.done.load(Ordering::Acquire) } else { self.ev.signaledValue() }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TimelineState> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// From the feedback handler of the commit that took the timeline to `value`.
    pub fn complete(&self, value: u64) {
        let mut st = self.lock();
        let mut done = self.done.load(Ordering::Relaxed);
        if value <= done {
            return;
        }
        st.above.insert(value);
        while st.above.first() == Some(&(done + 1)) {
            st.above.pop_first();
            done += 1;
        }
        self.done.store(done, Ordering::Release);
        let mut ready = Vec::new();
        while st.fwd.front().is_some_and(|(at, _, _)| *at <= done) {
            ready.extend(st.fwd.pop_front());
        }
        drop(st);
        // Forwards first: a `wait` that returns (a rewind's wait_idle) finds them landed.
        for (_, f, v) in ready {
            crate::device::Fence::forward_landed(&f, v);
        }
        self.landed.fetch_max(done, Ordering::AcqRel);
        let _g = self.lock();
        self.cv.notify_all();
    }

    /// Sets the fence's shared event to `value` once this timeline reaches `at` (at once if it has).
    pub fn forward(&self, at: u64, f: FenceTarget, value: u64) {
        let mut st = self.lock();
        if self.done.load(Ordering::Acquire) >= at {
            drop(st);
            crate::device::Fence::forward_landed(&f, value);
            return;
        }
        st.fwd.push_back((at, f, value));
    }

    /// The forwards still to land, one per fence (its highest value), in registration order.
    pub fn pending_forwards(&self) -> Vec<(FenceTarget, u64)> {
        let st = self.lock();
        let mut out: Vec<(FenceTarget, u64)> = Vec::new();
        for (_, f, v) in &st.fwd {
            match out.iter_mut().find(|(g, _)| Arc::ptr_eq(g, f)) {
                Some((_, w)) => *w = (*w).max(*v),
                None => out.push((f.clone(), *v)),
            }
        }
        out
    }

    /// Blocks until the timeline reaches `value` or `timeout_ms` passes; whether it reached it.
    pub fn wait(&self, value: u64, timeout_ms: u64) -> bool {
        if !on() {
            return self.ev.waitUntilSignaledValue_timeoutMS(value, timeout_ms);
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        let mut st = self.lock();
        while self.landed.load(Ordering::Acquire) < value {
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            st = self.cv.wait_timeout(st, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
        true
    }
}
