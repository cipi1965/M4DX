// SPDX-License-Identifier: LGPL-3.0-or-later
//! Deferred Metal pipeline compiles (`M4DX_PSO_DEFER=1`, off by default; `M4DX_PSO_DEFER_THREADS=<n>`
//! sets the pool size, default 16: fewer threads finish the compiles later, research/pso_stutter.md).
//!
//! `CreateGraphicsPipelineState`/`CreateComputePipelineState` still do everything D3D12 can see on the
//! calling thread: the checks, DXBC conversion, DXIL rewrites, MSC (or its cache), `newLibraryWithData`
//! and the Metal descriptor, so every error the application can get back is still returned by Create*.
//! Only the Metal pipeline-state call, which compiles when Metal's compiler cache misses (~20 ms per
//! pipeline on M5 Max, research/pso_stutter.md), goes to a pool of the layer's own threads, and Create*
//! returns. The pipeline's first use (a draw or dispatch being encoded, usually on the queue's submit
//! thread) takes the state: if no pool thread has started the compile it runs it itself, if one is
//! running it waits, so a draw never uses a missing state. A compile that fails at that point (Metal
//! rejected a descriptor that MSC accepted; not seen on HZD or vkd3d) is logged and the pipeline's draws
//! and dispatches are dropped, as for `M4DX_SKIP_SHADERS`.
//!
//! The pool threads run at user-initiated QoS (below the queue threads' user-interactive), each job in
//! its own autorelease pool. Jobs own copies of their descriptors.
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use objc2::Message;
use objc2::rc::Retained;

use crate::device::Mtl;

/// M4DX_PSO_DEFER is set (and not 0). Read once.
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("M4DX_PSO_DEFER").is_ok_and(|v| !v.is_empty() && v != "0"))
}

fn threads() -> usize {
    std::env::var("M4DX_PSO_DEFER_THREADS").ok().and_then(|v| v.trim().parse::<usize>().ok()).filter(|&n| n > 0).unwrap_or(16).min(32)
}

type Make<T> = Box<dyn FnOnce() -> Result<Retained<T>, String> + Send>;

struct Slot<T: ?Sized + Message> {
    /// The compile, until some thread takes it.
    make: Mutex<Option<Make<T>>>,
    /// The result (None: the compile failed).
    done: OnceLock<Option<Mtl<T>>>,
    lock: Mutex<()>,
    cv: Condvar,
    what: &'static str,
}

impl<T: ?Sized + Message> Slot<T> {
    /// Runs the compile if nobody has taken it yet; returns false if another thread has.
    fn run(&self) -> bool {
        let Some(make) = self.make.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return false;
        };
        let r = objc2::rc::autoreleasepool(|_| make());
        let r = match r {
            Ok(s) => Some(Mtl(s)),
            Err(e) => {
                eprintln!("m4dx: deferred {} pipeline compile failed: {e} (its draws/dispatches are dropped)", self.what);
                None
            }
        };
        let _ = self.done.set(r);
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.cv.notify_all();
        true
    }
}

trait Job: Send + Sync {
    fn run(&self);
}
impl<T: ?Sized + Message> Job for Slot<T> {
    fn run(&self) {
        Slot::run(self);
    }
}

/// A Metal pipeline state that may still be compiling.
pub struct Lazy<T: ?Sized + Message> {
    ready: Option<Mtl<T>>,
    slot: Option<Arc<Slot<T>>>,
}

// The slot's closure is Send; the result is a thread-safe Metal object (Mtl).
unsafe impl<T: ?Sized + Message> Send for Slot<T> {}
unsafe impl<T: ?Sized + Message> Sync for Slot<T> {}

impl<T: ?Sized + Message + 'static> Lazy<T> {
    /// An already created state (the default path: byte-for-byte what Create* did before).
    pub fn ready(s: Retained<T>) -> Self {
        Lazy { ready: Some(Mtl(s)), slot: None }
    }

    /// Queues `make` on the pool; the state is made by whichever comes first, a pool thread or `get`.
    pub fn defer(what: &'static str, make: Make<T>) -> Self {
        let slot = Arc::new(Slot { make: Mutex::new(Some(make)), done: OnceLock::new(), lock: Mutex::new(()), cv: Condvar::new(), what });
        crate::stats::count(crate::stats::PSO_DEFERRED, 1);
        submit(slot.clone());
        Lazy { ready: None, slot: Some(slot) }
    }

    /// The state, waiting for (or running) its compile first. None if the compile failed.
    pub fn get(&self) -> Option<&T> {
        if let Some(s) = &self.ready {
            return Some(s);
        }
        let slot = self.slot.as_ref()?;
        if let Some(r) = slot.done.get() {
            return r.as_deref();
        }
        crate::stats::timed(crate::stats::PSO_DEFER_WAIT, || {
            if !slot.run() {
                let mut g = slot.lock.lock().unwrap_or_else(|e| e.into_inner());
                while slot.done.get().is_none() {
                    g = slot.cv.wait(g).unwrap_or_else(|e| e.into_inner());
                }
            }
        });
        slot.done.get().and_then(|r| r.as_deref())
    }

    /// The compile has finished (m4dx-replay --pso-bench).
    pub fn is_ready(&self) -> bool {
        self.ready.is_some() || self.slot.as_ref().is_some_and(|s| s.done.get().is_some())
    }
}

struct Pool {
    jobs: Mutex<VecDeque<Arc<dyn Job>>>,
    cv: Condvar,
}

fn submit(job: Arc<dyn Job>) {
    static POOL: OnceLock<Pool> = OnceLock::new();
    let mut started = false;
    let p = POOL.get_or_init(|| {
        started = true;
        Pool { jobs: Mutex::new(VecDeque::new()), cv: Condvar::new() }
    });
    if started {
        for i in 0..threads() {
            let _ = std::thread::Builder::new().name(format!("m4dx-pso-{i}")).spawn(move || {
                unsafe { set_initiated_qos() };
                let p = POOL.get().expect("pso pool");
                loop {
                    let job = {
                        let mut q = p.jobs.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(j) = q.pop_front() {
                                break j;
                            }
                            q = p.cv.wait(q).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    job.run();
                }
            });
        }
    }
    p.jobs.lock().unwrap_or_else(|e| e.into_inner()).push_back(job);
    p.cv.notify_one();
}

unsafe extern "C" {
    fn pthread_set_qos_class_self_np(qos: u32, relative_priority: i32) -> i32;
}
const QOS_CLASS_USER_INITIATED: u32 = 0x19;

/// # Safety
/// Call on a thread of the layer's own.
unsafe fn set_initiated_qos() {
    unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INITIATED, 0) };
}

/// Lets a value that isn't Send (a Metal descriptor copy only the job touches) move into a job.
pub struct SendBox<T>(pub T);
unsafe impl<T> Send for SendBox<T> {}
