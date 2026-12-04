// SPDX-License-Identifier: LGPL-3.0-or-later
//! M4DX_STATS=1: CPU time spent in the layer's entry points, printed every 2 s to stderr
//! (`m4dx stats: <slot> n=<calls> ms=<total> max=<longest call>` per slot with calls in the window).
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::OnceLock;
use std::time::Instant;

pub const SUBMIT: usize = 0;
pub const PRESENT: usize = 1;
pub const PSO_GRAPHICS: usize = 2;
pub const PSO_COMPUTE: usize = 3;
pub const MSC: usize = 4;
pub const FENCE_WAIT: usize = 5;
pub const QUEUE_SIGNAL: usize = 6;
pub const RESIDENCY: usize = 7;
pub const ENCODERS: usize = 8; // count only
pub const COMMITS: usize = 9; // count only
pub const BARRIERS: usize = 10; // count only: queue barriers encoded (encoders - barriers = barriers saved)
pub const MSC_CACHE_HIT: usize = 11; // count only
pub const LISTS: usize = 12; // count only: command lists submitted
pub const PARALLEL: usize = 13; // count only: submissions encoded in parallel
pub const ENCODED_AT_CLOSE: usize = 14; // count only: lists encoded at Close
const NAMES: [&str; 15] = [
    "submit", "present", "pso_graphics", "pso_compute", "msc", "fence_wait", "queue_signal", "residency_commit", "encoders", "commits", "barriers",
    "msc_cache_hit", "lists", "parallel", "encoded_at_close"];

struct Slot {
    n: AtomicU64,
    ns: AtomicU64,
    max: AtomicU64,
}
#[allow(clippy::declare_interior_mutable_const)]
const ZERO: Slot = Slot { n: AtomicU64::new(0), ns: AtomicU64::new(0), max: AtomicU64::new(0) };
static SLOTS: [Slot; 15] = [ZERO; 15];
static LAST: AtomicU64 = AtomicU64::new(0);

fn start() -> Option<&'static Instant> {
    static T0: OnceLock<Option<Instant>> = OnceLock::new();
    T0.get_or_init(|| std::env::var_os("M4DX_STATS").map(|_| Instant::now())).as_ref()
}

pub fn enabled() -> bool {
    start().is_some()
}

pub fn count(slot: usize, n: u64) {
    if enabled() {
        SLOTS[slot].n.fetch_add(n, Relaxed);
    }
}

/// Runs `f`, adding its wall time to `slot` when M4DX_STATS is set.
pub fn timed<R>(slot: usize, f: impl FnOnce() -> R) -> R {
    let Some(t0) = start() else { return f() };
    let a = Instant::now();
    let r = f();
    let ns = a.elapsed().as_nanos() as u64;
    let s = &SLOTS[slot];
    s.n.fetch_add(1, Relaxed);
    s.ns.fetch_add(ns, Relaxed);
    s.max.fetch_max(ns, Relaxed);
    report(t0);
    r
}

fn report(t0: &Instant) {
    let now = t0.elapsed().as_millis() as u64;
    let last = LAST.load(Relaxed);
    if now < last + 2000 || LAST.compare_exchange(last, now, Relaxed, Relaxed).is_err() {
        return;
    }
    let mut line = format!("m4dx stats: t={:.1}s window={}ms", now as f64 / 1e3, now - last);
    for (i, s) in SLOTS.iter().enumerate() {
        let n = s.n.swap(0, Relaxed);
        let ns = s.ns.swap(0, Relaxed);
        let max = s.max.swap(0, Relaxed);
        if n > 0 {
            if ns > 0 {
                line += &format!(" | {} n={} ms={:.1} max={:.2}", NAMES[i], n, ns as f64 / 1e6, max as f64 / 1e6);
            } else {
                line += &format!(" | {} n={}", NAMES[i], n);
            }
        }
    }
    eprintln!("{line}");
}
