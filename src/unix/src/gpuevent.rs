// SPDX-License-Identifier: LGPL-3.0-or-later
//! `M4DX_GPU_EVENT` (on by default since 2026-12-07, NOTES.md; `=0` restores the old path): the app's queues signal an
//! `MTLSharedEvent` only for fences another queue has waited on, and before a queue Wait that is still open.
//!
//! On Apple8 (M2 Pro) every `MTLSharedEvent` signal a queue encodes idles the GPU for 10-23 µs, and a queue
//! wait on a shared event whose value was signalled just before costs ~30 µs; a non-shared `MTLEvent`
//! signal or wait costs ~0 (research/m3vm4_copyts.md §3). Without the flag M4DX signals a shared event
//! twice over: the queue timeline after every commit, and the app fence's event at every
//! ID3D12CommandQueue::Signal (hzd4: ~28 + ~22 per frame).
//!
//! With the flag:
//! - **Queue timeline:** signalled only before a queue Wait that is still open, and before a Signal on the shared path. What the CPU needs from it (allocator, upload-ring and encode-context
//!   reuse, the ExecuteCommandLists idle skip, deferred releases, `wait_idle`, timestamp jobs) comes from
//!   the commit feedback handlers instead: `Timeline` keeps the highest value below which every commit
//!   has completed (commits may complete out of order on an MTL4 queue, so it waits for the gaps).
//! - **Fence Signal on the GPU:** a forward: when the queue's timeline reaches the commit the Signal follows, the
//!   CPU sets the fence's shared event to the value (`Timeline::forward`). Every CPU observer of the
//!   fence (GetCompletedValue, SetEventOnCompletion, Wait, the replayer) keeps reading the shared event,
//!   and the timestamp jobs of those commits have run by then (they run in the same feedback handlers,
//!   before the forward).
//! - **Fence Wait on the GPU:** on the shared event. From the first Wait on a value not reached yet, queues signal that fence's
//!   shared event on the GPU at every Signal (`Fence::shared_signal_wanted`), so no Wait needs a CPU round trip.
//! - **No Wait on a non-shared `MTLEvent`** (until 2026-12-25 Waits used one per fence, free on Apple8). Metal 4 ties queues
//!   linked by one together: when queue A has waited on an MTLEvent of queue B and B then blocks in a queue Wait, A's commit
//!   feedback is held back until B goes on, although A's work is done (bench/fbcross.m; never with a shared event). If the
//!   app needs A's fence value to end B's Wait, everything stands still until Metal drops B's Wait after ~4 s and the work
//!   behind it runs early (research/queue_stall.md).
//!   The swapchain's present queue still uses two (`ready`, `shown`, swapchain.rs), once each per frame. They can delay
//!   feedback, and with it a fence value. Fences signalled before an app Wait on the app's queue are on the GPU by then (`flush_before_wait`).
//!   A circle is possible with the present thread, by reading; never seen. `shown` needs that thread, which first waits on the CPU for the
//!   app queue's commit feedback (`present_job`), and the app queue's wait for `shown` can hold that feedback back. Metal would end it after
//!   ~4 s. research/queue_stall.md.
//! - A queue Wait on a value the fence already has isn't encoded at all.
//! - A Signal right after a queue Wait (no commit between) commits an empty command buffer first, so the
//!   forward's commit comes after the wait.
//! - **Before a queue Wait that may block** (`Queue::flush_before_wait`): Metal 4 holds back the commit feedback
//!   of a command buffer still running when a `waitForEvent` is encoded after it on the same queue, until that
//!   wait ends (bench/fwdhold.m, M5 Max). The forwards and the timeline of those commits then wait for the Wait:
//!   a Signal before the Wait stayed invisible to the CPU, and when the app needed it to provide the waited value
//!   (an ID3D12Fence wait, then the Signal another queue waits for), Metal dropped the GPU wait after 4 s and the
//!   work behind it ran early (tests/sync/waitfeedback.cpp; the likely cause of Hellblade's GPU page faults with
//!   async compute on the M2 Pro, NOTES.md 2026-12-13). So such a Wait is preceded by GPU signals of the queue's
//!   shared timeline and of the shared events of its forwards still pending, as the shared path does, and
//!   `Timeline::value` and `wait` read the timeline event once it has been signalled so. Only for forwards not
//!   signalled on the GPU yet whose commits haven't reported: Waits on values already reached, idle queues and
//!   queues with no Signal since their last report (HZD's Waits) add nothing. `M4DX_GPU_EVENT_FLUSH=0`: off.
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

/// `M4DX_GPU_EVENT_WAITS=1` (default off; only to measure what it saves): queue Waits on the fence's GPU event, as M4DX did
/// from 2026-12-07 to 2026-12-25. Not for play: it can stall the queues for ~4 s and then let work run before its Wait
/// (the module's comment). Read once.
pub fn waits() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_GPU_EVENT_WAITS").is_ok_and(|v| v.trim() == "1"))
}

/// `M4DX_GPU_EVENT_FLUSH`: on unless `=0` (`Queue::flush_before_wait`). Read once.
pub fn flush_on() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| !std::env::var("M4DX_GPU_EVENT_FLUSH").is_ok_and(|v| v.trim() == "0"))
}

/// `M4DX_PRESENT_WAKE=event` (default off, swapchain.rs): the present thread waits for a frame on a shared event the app's queue
/// signals, and `Timeline::gpu_signalled` wakes the threads in `Timeline::wait`. Read once.
pub fn wake_event() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_PRESENT_WAKE").is_ok_and(|v| v.trim() == "event"))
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
    /// The highest value `ev` was signalled to on the GPU (M4DX_GPU_EVENT: before a queue Wait, or by a Signal on the
    /// shared path), with every forward registered up to it signalled on the GPU too. 0: never, `ev` isn't read.
    gpu: AtomicU64,
    st: Mutex<TimelineState>,
    cv: Condvar,
}

/// `value` for `fence` once the timeline reaches `at`.
struct Forward {
    at: u64,
    fence: FenceTarget,
    value: u64,
    /// Also signalled on the GPU, right after the timeline event's signal of this value (0: not).
    gpu_at: u64,
}

#[derive(Default)]
struct TimelineState {
    /// Completed commits above `done` (one below them hasn't reported yet).
    above: BTreeSet<u64>,
    /// Fence values to forward once `done` reaches the first element, in registration order.
    fwd: std::collections::VecDeque<Forward>,
    /// Forwards registered so far, and how many of them the queue has already signalled on the GPU
    /// (`take_unsignalled_forwards`): each is signalled on the GPU at most once.
    registered: u64,
    gpu_signalled: u64,
    /// A thread is landing forwards it took off `fwd` (`complete`). Only one at a time, and it takes what becomes due
    /// meanwhile, so fence values become visible in the order of their Signals.
    landing: bool,
}

impl Timeline {
    pub fn new(ev: &Retained<ProtocolObject<dyn MTLSharedEvent>>) -> Arc<Timeline> {
        Arc::new(Timeline { ev: Mtl(ev.clone()), done: AtomicU64::new(0), landed: AtomicU64::new(0), gpu: AtomicU64::new(0), st: Mutex::new(TimelineState::default()), cv: Condvar::new() })
    }

    /// The value below which every commit has completed.
    pub fn value(&self) -> u64 {
        if !on() {
            return self.ev.signaledValue();
        }
        let done = self.done.load(Ordering::Acquire);
        // Feedback may be held back behind a queue Wait (`Queue::flush_before_wait`): the GPU-signalled event then knows more.
        if self.gpu.load(Ordering::Acquire) > done { done.max(self.ev.signaledValue()) } else { done }
    }

    /// The queue encoded a GPU signal of the timeline event to `value`, after GPU signals of the forwards registered
    /// so far (`Queue::flush_before_wait`, the shared path of `Queue::signal_gpu`).
    pub fn gpu_signalled(&self, value: u64) {
        self.gpu.fetch_max(value, Ordering::AcqRel);
        if wake_event() {
            self.wake();
        }
    }

    /// A thread that went to sleep in `wait` before the GPU signal was encoded waits for commit feedback, which the Wait behind
    /// that signal may hold back: it looks again and polls the event from now on. Under the lock, or it could fall asleep between
    /// its look and this call.
    fn wake(&self) {
        let _st = self.lock();
        self.cv.notify_all();
    }

    /// Whether the GPU has passed `value` and with it every forward up to it (feedback may not have reported it yet).
    fn gpu_reached(&self, value: u64) -> bool {
        self.gpu.load(Ordering::Acquire) >= value && self.ev.signaledValue() >= value
    }

    /// Whether a GPU signal encoded after commit `at` has landed as the CPU sees it: the GPU does it right after the timeline
    /// event's own signal of `at` (`Queue::signal_gpu`). No lock taken: called under a fence's.
    pub fn reached(&self, at: u64) -> bool {
        self.done.load(Ordering::Acquire) >= at || self.ev.signaledValue() >= at
    }

    /// Runs `f` on the fence listener's queue once the timeline event reaches `at`.
    pub fn notify(&self, at: u64, f: impl Fn() + 'static) {
        crate::device::listen(&self.ev, at, f);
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
        if st.landing {
            return; // that thread lands the forwards due now too, after its own
        }
        st.landing = true;
        loop {
            let done = self.done.load(Ordering::Relaxed);
            let mut ready = Vec::new();
            while st.fwd.front().is_some_and(|f| f.at <= done) {
                ready.extend(st.fwd.pop_front());
            }
            if ready.is_empty() {
                // Forwards first: a `wait` that returns (a rewind's wait_idle) finds them landed.
                self.landed.store(done, Ordering::Release);
                st.landing = false;
                self.cv.notify_all();
                return;
            }
            drop(st);
            for f in ready {
                // The GPU signal that took this forward over has landed already: an app may have seen the value and rewound the
                // fence before this feedback came, and must not get the old value back.
                let late = f.gpu_at != 0 && self.ev.signaledValue() >= f.gpu_at;
                crate::device::Fence::forward_landed(&f.fence, f.value, late);
            }
            st = self.lock();
        }
    }

    /// Sets the fence's shared event to `value` once this timeline reaches `at` (at once if it has and every forward
    /// before this one has landed; `landed` only changes under the lock).
    pub fn forward(&self, at: u64, f: FenceTarget, value: u64) {
        let mut st = self.lock();
        if self.landed.load(Ordering::Acquire) >= at {
            drop(st);
            crate::device::Fence::forward_landed(&f, value, false);
            return;
        }
        st.fwd.push_back(Forward { at, fence: f, value, gpu_at: 0 });
        st.registered += 1;
    }

    /// Whether a forward still to land hasn't been signalled on the GPU yet (`take_unsignalled_forwards`).
    pub fn has_unsignalled_forwards(&self) -> bool {
        let st = self.lock();
        ((st.registered - st.gpu_signalled) as usize).min(st.fwd.len()) > 0
    }

    /// The forwards still to land that the queue hasn't signalled on the GPU yet, one per fence (its highest value), in
    /// registration order; they count as signalled from now on, behind the timeline event's signal of `at`. A second GPU signal of one, encoded behind more work (a
    /// Wait), could land after another queue had taken the fence higher and lower it again.
    pub fn take_unsignalled_forwards(&self, at: u64) -> Vec<(FenceTarget, u64)> {
        let mut st = self.lock();
        // Forwards being landed are off the list, so the GPU signals encoded next could overtake them: a few µs at most (it
        // takes fence locks only, and callers hold none).
        while st.landing {
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        let skip = st.fwd.len().saturating_sub((st.registered - st.gpu_signalled) as usize);
        st.gpu_signalled = st.registered;
        let mut out: Vec<(FenceTarget, u64)> = Vec::new();
        for f in st.fwd.iter_mut().skip(skip) {
            f.gpu_at = at;
            match out.iter_mut().find(|(g, _)| Arc::ptr_eq(g, &f.fence)) {
                Some((_, w)) => *w = (*w).max(f.value),
                None => out.push((f.fence.clone(), f.value)),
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
        while self.landed.load(Ordering::Acquire) < value && !self.gpu_reached(value) {
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            // Signalled on the GPU up to `value`: nothing notifies the condvar when the event gets there, so poll it.
            let slice = if self.gpu.load(Ordering::Acquire) >= value { std::time::Duration::from_millis(1) } else { deadline - now };
            st = self.cv.wait_timeout(st, slice.min(deadline - now)).unwrap_or_else(|e| e.into_inner()).0;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn timeline() -> (Mtl<ProtocolObject<dyn MTLSharedEvent>>, Arc<Timeline>) {
        let ev = MTLCreateSystemDefaultDevice().unwrap().newSharedEvent().unwrap();
        (Mtl(ev.clone()), Timeline::new(&ev))
    }

    /// The order of the late pictures: the thread sleeps, then the GPU signal is encoded and lands; feedback never comes.
    #[test]
    fn a_gpu_signal_wakes_a_thread_that_already_waits() {
        for _ in 0..50 {
            let (ev, tl) = timeline();
            let t = tl.clone();
            let th = std::thread::spawn(move || {
                let s = Instant::now();
                (t.wait(1, 3000), s.elapsed())
            });
            std::thread::sleep(Duration::from_millis(3));
            tl.gpu.fetch_max(1, Ordering::AcqRel);
            tl.wake();
            ev.setSignaledValue(1);
            let (ok, d) = th.join().unwrap();
            assert!(ok && d < Duration::from_millis(1000), "woke after {d:?}");
        }
    }

    /// Woken before the event has the value: goes on waiting, and gives up at its deadline.
    #[test]
    fn a_wake_alone_ends_no_wait() {
        let (_ev, tl) = timeline();
        let t = tl.clone();
        let th = std::thread::spawn(move || t.wait(1, 60));
        std::thread::sleep(Duration::from_millis(5));
        tl.gpu.fetch_max(1, Ordering::AcqRel);
        tl.wake();
        assert!(!th.join().unwrap());
    }
}
