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
use objc2::Message;
use objc2::runtime::ProtocolObject;
use objc2_metal::*;

use crate::device::Mtl;

/// `M4DX_GPU_EVENT`: on unless `=0`. Read once.
pub fn on() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| !std::env::var("M4DX_GPU_EVENT").is_ok_and(|v| v.trim() == "0"))
}

/// `M4DX_GPU_EVENT_LEAN=1` (default off): shorthand for `M4DX_GPU_EVENT_HANDOFF=1`, `M4DX_GPU_EVENT_SIGNAL_NARROW=1` and
/// `M4DX_GPU_EVENT_FLUSH=2`, the three ways below to encode fewer `MTLSharedEvent` signals and waits (10-35 µs of GPU
/// idle each on Apple8, research/m3vm4_copyts.md §3) with UE4's async compute. Each variable set on its own wins.
fn lean() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_GPU_EVENT_LEAN").is_ok_and(|v| !v.trim().is_empty() && v.trim() != "0"))
}

fn flag(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// `M4DX_GPU_EVENT_HANDOFF=1` (`Fence::gpu_event_locked`): a fence signalled by a queue other than its GPU event's owner
/// while no GPU signal of it is outstanding gets a fresh GPU event owned by that queue, instead of turning multi-queue
/// (every later Signal and Wait on the shared event) for good. UE4's FD3D12FenceCorePool hands a fence back out to
/// whichever queue needs one once GetCompletedValue has reached its last value. Read once.
pub fn handoff_on() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| flag("M4DX_GPU_EVENT_HANDOFF").map_or(lean(), |v| v != "0"))
}

/// `M4DX_GPU_EVENT_SIGNAL_NARROW=1` (`Fence::shared_signal_wanted`): a pending queue Wait on the shared event makes a
/// Signal go to the shared event on the GPU only if the Signal's value reaches the Wait's; lower values are forwarded
/// as usual (the shared signal that releases the Wait signals the earlier forwards on the GPU first). Read once.
pub fn signal_narrow() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| flag("M4DX_GPU_EVENT_SIGNAL_NARROW").map_or(lean(), |v| v != "0"))
}

/// `M4DX_GPU_EVENT_FLUSH=2` (`Queue::flush_before_wait`): flush before a Wait only while some queue has a Wait
/// outstanding whose value no GPU signal was asked for (`note_unpromised`), this one included. Read once.
pub fn flush_narrow() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| flag("M4DX_GPU_EVENT_FLUSH").map_or(lean(), |v| v == "2"))
}

/// Queue Waits encoded on a shared event for a value no Signal had been asked for (the CPU, or a Signal not called
/// yet, provides it), with when they were encoded. The feedback held back behind a pending Wait (`flush_before_wait`)
/// can only deadlock through one of these: a Wait whose value a GPU signal was asked for ends once that queue gets
/// there, and that queue's own Waits are GPU-promised too unless one of them is listed here.
static UNPROMISED: Mutex<Vec<(Mtl<ProtocolObject<dyn MTLSharedEvent>>, u64, std::time::Instant)>> = Mutex::new(Vec::new());

/// Metal 4 lets a queue go past a Wait that hasn't resolved after ~4 s; entries older than this are dropped.
const UNPROMISED_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(6);

/// `M4DX_GPU_EVENT_FLUSH=2`: a queue Wait for `value` was encoded on `ev`, which hasn't reached it, and no GPU
/// signal of it was asked for.
pub fn note_unpromised(ev: &ProtocolObject<dyn MTLSharedEvent>, value: u64) {
    UNPROMISED.lock().unwrap_or_else(|e| e.into_inner()).push((Mtl(ev.retain()), value, std::time::Instant::now()));
}

/// `M4DX_GPU_EVENT_FLUSH=2`: whether a Wait `note_unpromised` listed is still outstanding (its event below the value).
pub fn unpromised_outstanding() -> bool {
    let mut w = UNPROMISED.lock().unwrap_or_else(|e| e.into_inner());
    if w.is_empty() {
        return false;
    }
    let now = std::time::Instant::now();
    w.retain(|(ev, v, t)| ev.signaledValue() < *v && now.duration_since(*t) < UNPROMISED_MAX_AGE);
    !w.is_empty()
}

/// `M4DX_GPU_EVENT_FLUSH`: on unless `=0` (`Queue::flush_before_wait`). Read once.
pub fn flush_on() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| !std::env::var("M4DX_GPU_EVENT_FLUSH").is_ok_and(|v| v.trim() == "0"))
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

#[derive(Default)]
struct TimelineState {
    /// Completed commits above `done` (one below them hasn't reported yet).
    above: BTreeSet<u64>,
    /// Fence values to forward once `done` reaches the first element, in registration order.
    fwd: std::collections::VecDeque<(u64, FenceTarget, u64)>,
    /// Forwards registered so far, and how many of them the queue has already signalled on the GPU
    /// (`take_unsignalled_forwards`): each is signalled on the GPU at most once.
    registered: u64,
    gpu_signalled: u64,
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
    }

    /// Whether the GPU has passed `value` and with it every forward up to it (feedback may not have reported it yet).
    fn gpu_reached(&self, value: u64) -> bool {
        self.gpu.load(Ordering::Acquire) >= value && self.ev.signaledValue() >= value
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
        st.registered += 1;
    }

    /// Whether a forward still to land hasn't been signalled on the GPU yet (`take_unsignalled_forwards`).
    pub fn has_unsignalled_forwards(&self) -> bool {
        let st = self.lock();
        ((st.registered - st.gpu_signalled) as usize).min(st.fwd.len()) > 0
    }

    /// The forwards still to land that the queue hasn't signalled on the GPU yet, one per fence (its highest value), in
    /// registration order; they count as signalled from now on. A second GPU signal of one, encoded behind more work (a
    /// Wait), could land after another queue had taken the fence higher and lower it again.
    pub fn take_unsignalled_forwards(&self) -> Vec<(FenceTarget, u64)> {
        let mut st = self.lock();
        let skip = st.fwd.len().saturating_sub((st.registered - st.gpu_signalled) as usize);
        st.gpu_signalled = st.registered;
        let mut out: Vec<(FenceTarget, u64)> = Vec::new();
        for (_, f, v) in st.fwd.iter().skip(skip) {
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
