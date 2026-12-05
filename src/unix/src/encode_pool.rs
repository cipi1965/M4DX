// SPDX-License-Identifier: LGPL-3.0-or-later
//! `M4DX_ENCODE_ASYNC=<threads>`: encode command lists on a pool of the layer's own threads instead of
//! inside `ID3D12GraphicsCommandList::Close` on the app's thread (default off: Close encodes, as before).
//!
//! Close copies the stream and queues the list (`Allocator::encode_async`); ExecuteCommandLists waits only
//! for the lists it submits (`Encoded::wait`, which encodes a list itself if no pool thread has started it
//! yet) and then commits them in order exactly as with encoding at Close. D3DMetal encodes after
//! ExecuteCommandLists on 4-5 threads of its own (research/live_cpu_pacing.md); this keeps encoding before
//! the submit, but off the app's job chain.
//!
//! The threads are plain pthreads of the unix side (std::thread), created once on first use. They never
//! call into Wine or the PE side: they only run the Rust encoder and Metal, like Metal's own dispatch
//! threads and the parallel-encode scoped threads (`M4DX_PARALLEL_ENCODE`). Each job runs in its own
//! autorelease pool, at user-interactive QoS (P-cores).
//!
//! Handle lifetime: handles are raw `Box<Object>` addresses, and a queued encode looks objects up by
//! handle after Close returned. A buffer, texture, pipeline or root signature released while encodes are
//! in flight is parked here (the Box stays allocated, so the address is neither freed nor reused) until
//! every job queued before the release has finished, then released normally (`handles::release_now`).
//! D3D12 requires those objects to outlive the lists' execution, so this only matters for lists that are
//! closed and then never executed.
use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, Once, OnceLock};

use crate::queue::Encoded;

/// Pool threads from `M4DX_ENCODE_ASYNC=<n>` (0 or unset: off). Read once.
pub fn threads() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| std::env::var("M4DX_ENCODE_ASYNC").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0).min(32))
}

/// `M4DX_ENCODE_ASYNC=queue`: ExecuteCommandLists and Signal go to a per-queue thread that encodes each
/// call's lists into one command buffer (in chunks, `queue_chunk`) and commits it (`Queue::enqueue`); Wait drains it first. Lists aren't encoded at
/// Close (as with M4DX_ENCODE_AT_SUBMIT=1). Read once.
pub fn deferred_submit() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_ENCODE_ASYNC").is_ok_and(|v| v.trim() == "queue"))
}

/// `M4DX_ENCODE_ASYNC=queue` chunked commits: (encoders, µs). The queue thread ends and commits the call's
/// command buffer at a list boundary once at least `M4DX_QUEUE_CHUNK` encoders or `M4DX_QUEUE_CHUNK_US` µs of
/// encoding have gone into it, and continues the call in a new one, so the GPU starts on the head of a big
/// ExecuteCommandLists while the tail is still being encoded (the driver processes a command buffer after its
/// commit before the GPU can start it). Never inside a render pass carried across lists; the call's barrier
/// stays at the start of the first chunk. Defaults: 8 encoders, no time budget (hzd3 replay, M5 Max: 15 -> 25
/// command buffers per frame, GPU span -13 %, 4/8/16 within noise of each other). `M4DX_QUEUE_CHUNK=0` with
/// `M4DX_QUEUE_CHUNK_US` unset or 0: one command buffer per call (#208). Read once.
pub fn queue_chunk() -> (u32, u64) {
    static V: OnceLock<(u32, u64)> = OnceLock::new();
    *V.get_or_init(|| {
        let get = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(d);
        (get("M4DX_QUEUE_CHUNK", 8).min(u32::MAX as u64) as u32, get("M4DX_QUEUE_CHUNK_US", 0))
    })
}

/// `M4DX_QUEUE_THREADS=<n>` (with `M4DX_ENCODE_ASYNC=queue`): threads that encode the chunks of one
/// ExecuteCommandLists call: the queue's thread plus `n - 1` helpers shared by all queues (`helper`).
/// Default 1: the queue's thread encodes every chunk itself (#210). Read once.
pub fn queue_threads() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| std::env::var("M4DX_QUEUE_THREADS").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(1).clamp(1, 16))
}

/// `M4DX_QUEUE_PAR_CHUNKS=<k>`: a call encoded on `queue_threads` threads is cut into about k chunks per
/// thread (default 2), at list boundaries only. Read once.
pub fn queue_par_chunks() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| std::env::var("M4DX_QUEUE_PAR_CHUNKS").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(2).clamp(1, 64))
}

type HelperJob = Box<dyn FnOnce() + Send>;

struct Helpers {
    jobs: Mutex<VecDeque<HelperJob>>,
    cv: Condvar,
}

/// Runs `job` on one of the `queue_threads() - 1` helper threads (started on first use). The caller
/// must not depend on a helper ever starting it: a queue thread takes back chunks no helper has started.
pub(crate) fn helper(job: HelperJob) {
    static H: OnceLock<Helpers> = OnceLock::new();
    static START: Once = Once::new();
    let h = H.get_or_init(|| Helpers { jobs: Mutex::new(VecDeque::new()), cv: Condvar::new() });
    START.call_once(|| {
        for i in 0..queue_threads().saturating_sub(1) {
            let r = std::thread::Builder::new().name(format!("m4dx-chunk-{i}")).stack_size(8 << 20).spawn(move || {
                unsafe { set_interactive_qos() };
                let h = H.get().expect("helpers");
                loop {
                    let job = {
                        let mut q = h.jobs.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(j) = q.pop_front() {
                                break j;
                            }
                            q = h.cv.wait(q).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    objc2::rc::autoreleasepool(|_| job());
                }
            });
            if let Err(e) = r {
                crate::log(&format!("queue chunk helper {i}: {e}"));
            }
        }
    });
    h.jobs.lock().unwrap_or_else(|e| e.into_inner()).push_back(job);
    h.cv.notify_one();
}

struct State {
    jobs: VecDeque<Arc<Encoded>>,
    next_ticket: u64,
    /// Tickets of jobs queued or running.
    inflight: BTreeSet<u64>,
    /// (next_ticket at release, handle): released handles waiting for the jobs queued before them.
    grave: Vec<(u64, u64)>,
}

struct Pool {
    st: Mutex<State>,
    cv: Condvar,
}

static POOL: OnceLock<Pool> = OnceLock::new();

/// Ticket and handle-graveyard state; no threads.
fn state() -> &'static Pool {
    POOL.get_or_init(|| Pool { st: Mutex::new(State { jobs: VecDeque::new(), next_ticket: 1, inflight: BTreeSet::new(), grave: Vec::new() }), cv: Condvar::new() })
}

/// A ticket for work that may look up handles later (a queued ExecuteCommandLists, M4DX_ENCODE_ASYNC=queue):
/// handles released from now on wait for `finished(ticket)`.
pub(crate) fn ticket() -> u64 {
    let mut st = state().st.lock().unwrap_or_else(|e| e.into_inner());
    let t = st.next_ticket;
    st.next_ticket += 1;
    st.inflight.insert(t);
    t
}

fn pool() -> &'static Pool {
    static START: Once = Once::new();
    let p = state();
    START.call_once(|| {
        for i in 0..threads().max(1) {
            let r = std::thread::Builder::new().name(format!("m4dx-encode-{i}")).stack_size(8 << 20).spawn(worker);
            if let Err(e) = r {
                crate::log(&format!("encode pool: thread {i}: {e}"));
            }
        }
    });
    p
}

/// The pool exists (some list was queued): releases may have to be deferred.
pub fn active() -> bool {
    POOL.get().is_some()
}

unsafe extern "C" {
    fn pthread_set_qos_class_self_np(qos: u32, relative_priority: i32) -> i32;
}
const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;

/// # Safety
/// Call on a thread of the layer's own (not the app's).
pub(crate) unsafe fn set_interactive_qos() {
    unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
}

fn worker() {
    unsafe { set_interactive_qos() };
    let p = POOL.get().expect("pool");
    loop {
        let job = {
            let mut st = p.st.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(j) = st.jobs.pop_front() {
                    break j;
                }
                st = p.cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        };
        // A no-op when ExecuteCommandLists already ran it, or the list was released first.
        job.run();
    }
}

/// Queues a job: `make` builds it with its ticket (under the pool lock, so tickets are in queue order).
pub(crate) fn submit(make: impl FnOnce(u64) -> Arc<Encoded>) -> Arc<Encoded> {
    let p = pool();
    let job = {
        let mut st = p.st.lock().unwrap_or_else(|e| e.into_inner());
        let t = st.next_ticket;
        st.next_ticket += 1;
        st.inflight.insert(t);
        let job = make(t);
        st.jobs.push_back(job.clone());
        job
    };
    p.cv.notify_one();
    job
}

/// A job finished (encoded, deferred, failed or cancelled): releases the handles it was holding back.
pub(crate) fn finished(ticket: u64) {
    let Some(p) = POOL.get() else { return };
    let ready = {
        let mut st = p.st.lock().unwrap_or_else(|e| e.into_inner());
        st.inflight.remove(&ticket);
        drain(&mut st)
    };
    for h in ready {
        unsafe { crate::handles::release_now(h) };
    }
}

fn drain(st: &mut State) -> Vec<u64> {
    if st.grave.is_empty() {
        return Vec::new();
    }
    // Every job with a ticket below this one is done.
    let low = st.inflight.first().copied().unwrap_or(st.next_ticket);
    let mut ready = Vec::new();
    st.grave.retain(|&(t, h)| {
        if t <= low {
            ready.push(h);
            false
        } else {
            true
        }
    });
    ready
}

/// Called for a released handle a queued encode might look up. True: parked, released later.
pub(crate) fn defer_release(h: u64) -> bool {
    let Some(p) = POOL.get() else { return false };
    let mut st = p.st.lock().unwrap_or_else(|e| e.into_inner());
    if st.inflight.is_empty() {
        return false;
    }
    let t = st.next_ticket;
    st.grave.push((t, h));
    true
}
