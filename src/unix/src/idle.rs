// SPDX-License-Identifier: LGPL-3.0-or-later
//! `M4DX_IDLE_PROBE=1` (default off): live attribution of GPU idle time. A diagnostic for the question
//! "what was the pipeline waiting for whenever the GPU went idle?", which the frame replay can't answer
//! (it has no app fence polling, no Present back-pressure and no frame-latency waits).
//!
//! - Every thread that enters M4DX keeps a ring of cheap state stamps (one u64 store per change: host
//!   time in ns << 8 | state). App threads: which unix call they are in (ExecuteCommandLists, queue Wait,
//!   Present, the frame-latency wait, fence polls/waits, ...), the queue drain or nextDrawable inside a
//!   call, or "outside M4DX after call X" (the app recording, Close in queue mode, or waiting on a Windows
//!   event). Queue submit threads (M4DX_ENCODE_ASYNC=queue): idle, encoding, committing, signalling.
//! - Every commit records its host time, its queue, the app thread that last submitted to that queue and
//!   the queue's submit thread. Commit feedback gives its GPU start and end.
//! - Spans are merged over all queues in GPU-start order (with a 60 ms holdback, so late feedback from
//!   another queue still fills a gap). A gap of at least `M4DX_IDLE_PROBE_US` µs (default 20) where no
//!   command buffer of any queue ran is attributed to what the next command buffer's app thread and queue
//!   thread were doing during the gap (time-weighted from their rings), and classified:
//!   `cpu_late` (the next command buffer was committed after the GPU went idle: the CPU was late) or
//!   `gpu_wait` (it was committed before: an event wait, waitForDrawable or Metal's own scheduling),
//!   `frame` (the GPU went idle after a Present's blit) or `mid` (mid-frame), and by the commits that were
//!   committed but not yet started when the gap began (`inflight`).
//! - Every 2 s: one `m4dx idle:` line (totals and per frame, and the breakdowns, largest first). With
//!   `M4DX_IDLE_PROBE=2` also one `m4dx idle gap:` line for each of the 12 largest gaps of the window;
//!   `=3` also one `m4dx idle span:` line per commit (its GPU start and end relative to the commit).
//! - Commits whose feedback has no GPU start (Metal reports 0 for some) start at max(the queue's previous
//!   end, their commit time), a lower bound; `est_starts=` counts them per frame and `unknown_ms=` is the
//!   time between those bounds and the commits' ends (busy or idle: the idle reported is a lower bound,
//!   idle + unknown an upper bound).
//!
//! Off, every hook is one load of a static flag.
use std::cell::Cell;
use std::sync::atomic::{AtomicPtr, AtomicU16, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Mutex, OnceLock};

/// 0 = off, 1 = on, 2 = on with per-gap lines.
fn level() -> u8 {
    static L: OnceLock<u8> = OnceLock::new();
    *L.get_or_init(|| match std::env::var("M4DX_IDLE_PROBE").ok().as_deref().map(str::trim) {
        None | Some("") | Some("0") => 0,
        Some("2") => 2,
        Some("3") => 3,
        Some(_) => 1,
    })
}

#[inline]
pub fn on() -> bool {
    level() != 0
}

fn threshold_ns() -> u64 {
    static T: OnceLock<u64> = OnceLock::new();
    *T.get_or_init(|| std::env::var("M4DX_IDLE_PROBE_US").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(20) * 1000)
}

/// Host time in ns, the clock of MTL4CommitFeedback's GPUStartTime/GPUEndTime (seconds).
pub fn now_ns() -> u64 {
    #[repr(C)]
    struct Tb {
        numer: u32,
        denom: u32,
    }
    unsafe extern "C" {
        fn mach_absolute_time() -> u64;
        fn mach_timebase_info(tb: *mut Tb) -> i32;
    }
    static TB: OnceLock<(u64, u64)> = OnceLock::new();
    let &(n, d) = TB.get_or_init(|| {
        let mut tb = Tb { numer: 1, denom: 1 };
        unsafe { mach_timebase_info(&mut tb) };
        (tb.numer.max(1) as u64, tb.denom.max(1) as u64)
    });
    let t = unsafe { mach_absolute_time() };
    if n == d { t } else { (t as u128 * n as u128 / d as u128) as u64 }
}

// ---- states -------------------------------------------------------------------------------------
// 0..32: inside unix call N (wire::m4dx_unix_call). 32..64: outside M4DX, the last call was N - 32.
const IN_CALL: u8 = 0;
const OUT_AFTER: u8 = 32;
pub const DRAIN: u8 = 64; // waiting for the queue's submit thread (Queue::drain)
pub const NEXT_DRAWABLE: u8 = 65;
pub const LATENCY_WAIT: u8 = 66; // the blocking fence wait in Present's throttle (non-waitable swapchains)
pub const COMMIT: u8 = 67; // inside the Metal commit
pub const QT_IDLE: u8 = 80; // queue thread: nothing queued
pub const QT_ENCODE: u8 = 81;
pub const QT_SIGNAL: u8 = 82;
pub const QT_PAR_WAIT: u8 = 83; // waiting for a helper's chunk (M4DX_QUEUE_THREADS)
pub const QT_ECL_WAIT: u8 = 84; // waiting for encodes done elsewhere
pub const QT_PRESENT: u8 = 85; // M4DX_PRESENT_ASYNC: the queued Present (drawable and blit)
const UNKNOWN: u8 = 255; // before the thread's ring reaches back (overrun) or never stamped

const CALLS: [&str; 32] = [
    "probe", "device_create", "release", "queue_create", "texture_create", "swapchain_create", "present", "ecl", "fence_create",
    "signal", "queue_wait", "fence_get", "fence_wait", "read_pixel", "buffer_create", "rootsig_create", "pso_gfx", "sampler_create",
    "view_create", "pso_cs", "heap_create", "alloc_info", "buffer_view", "sc_resize", "texture_rw", "allocator_create", "allocator_reset",
    "list_encode", "list_release", "gpu_timestamp", "fence_notify", "fence_notify_wait",
];
const C_PRESENT: u8 = 6;
const C_SUBMIT: u8 = 7;
const C_SIGNAL: u8 = 9;
const C_FENCE_GET: u8 = 11;
const C_FENCE_WAIT: u8 = 12;

fn state_name(s: u8) -> String {
    match s {
        0..32 => format!("in_{}", CALLS[s as usize]),
        32..64 => format!("out_after_{}", CALLS[(s - 32) as usize]),
        DRAIN => "drain".into(),
        NEXT_DRAWABLE => "next_drawable".into(),
        LATENCY_WAIT => "latency_wait".into(),
        COMMIT => "commit".into(),
        QT_IDLE => "idle".into(),
        QT_ENCODE => "encode".into(),
        QT_SIGNAL => "signal".into(),
        QT_PAR_WAIT => "par_wait".into(),
        QT_ECL_WAIT => "ecl_wait".into(),
        QT_PRESENT => "present".into(),
        UNKNOWN => "unknown".into(),
        _ => format!("s{s}"),
    }
}

// ---- per-thread rings ---------------------------------------------------------------------------
const RN: usize = 1 << 15;
const MAX_SLOTS: usize = 128;
pub const NO_SLOT: u16 = u16::MAX;

struct Ring {
    head: AtomicUsize,
    e: Box<[AtomicU64]>,
}
static RINGS: [AtomicPtr<Ring>; MAX_SLOTS] = [const { AtomicPtr::new(std::ptr::null_mut()) }; MAX_SLOTS];
static NSLOTS: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy)]
struct Tl {
    slot: u16,
    cur: u8,
    after_present: bool,
}
thread_local! {
    static TL: Cell<Tl> = const { Cell::new(Tl { slot: NO_SLOT, cur: UNKNOWN, after_present: false }) };
}

fn ring(slot: u16) -> Option<&'static Ring> {
    let p = RINGS.get(slot as usize)?.load(Acquire);
    unsafe { p.as_ref() }
}

fn register(tl: &mut Tl) {
    if tl.slot != NO_SLOT {
        return;
    }
    let i = NSLOTS.fetch_add(1, Relaxed);
    if i >= MAX_SLOTS {
        tl.slot = NO_SLOT - 1; // no ring: its gaps show as "unknown"
        return;
    }
    let r = Box::new(Ring { head: AtomicUsize::new(0), e: (0..RN).map(|_| AtomicU64::new(0)).collect() });
    RINGS[i].store(Box::into_raw(r), Release);
    tl.slot = i as u16;
}

fn stamp(tl: &mut Tl, s: u8) {
    if tl.cur == s {
        return;
    }
    register(tl);
    tl.cur = s;
    if let Some(r) = ring(tl.slot) {
        let h = r.head.load(Relaxed);
        r.e[h % RN].store((now_ns() << 8) | s as u64, Relaxed);
        r.head.store(h + 1, Release);
    }
}

/// Sets this thread's state.
#[inline]
pub fn mark(s: u8) {
    if on() {
        TL.with(|c| {
            let mut t = c.get();
            stamp(&mut t, s);
            c.set(t);
        });
    }
}

/// This thread's slot (registering it), for the commit records.
pub fn slot() -> u16 {
    TL.with(|c| {
        let mut t = c.get();
        register(&mut t);
        c.set(t);
        t.slot
    })
}

/// Sets a state until dropped, then restores the previous one.
pub struct Scope(u8);
impl Drop for Scope {
    fn drop(&mut self) {
        mark(self.0);
    }
}
#[inline]
pub fn scope(s: u8) -> Option<Scope> {
    if !on() {
        return None;
    }
    let prev = TL.with(|c| {
        let mut t = c.get();
        let p = t.cur;
        stamp(&mut t, s);
        c.set(t);
        p
    });
    Some(Scope(prev))
}

/// A unix call on an app thread (lib.rs entry): "in call" while it runs, "outside after call" after.
pub struct Call(u8);
impl Drop for Call {
    fn drop(&mut self) {
        let id = self.0;
        TL.with(|c| {
            let mut t = c.get();
            stamp(&mut t, OUT_AFTER + id);
            if id == C_PRESENT {
                t.after_present = true;
            }
            c.set(t);
        });
    }
}
pub fn call(id: u32) -> Call {
    let id = (id & 31) as u8;
    TL.with(|c| {
        let mut t = c.get();
        match id {
            // GetCompletedValue polls: no stamp on the way in, so a polling loop stamps once
            // ("out_after_fence_get" covers the loop).
            C_FENCE_GET => {}
            // The blocking wait right after Present (+ Signal + GetCompletedValue): DXGI's frame-latency throttle.
            C_FENCE_WAIT if t.after_present => stamp(&mut t, LATENCY_WAIT),
            _ => stamp(&mut t, IN_CALL + id),
        }
        if !matches!(id, C_SIGNAL | C_FENCE_GET | C_FENCE_WAIT | C_PRESENT) {
            t.after_present = false;
        }
        c.set(t);
    });
    if id == C_PRESENT {
        PRESENTS.fetch_add(1, Relaxed);
    }
    Call(id)
}

static PRESENTS: AtomicU64 = AtomicU64::new(0);

/// State of `slot` over [g0, g1): time per state, and the state at g0.
fn walk(slot: u16, g0: u64, g1: u64, out: &mut Vec<(u8, u64)>) -> u8 {
    let add = |out: &mut Vec<(u8, u64)>, s: u8, ns: u64| match out.iter_mut().find(|e| e.0 == s) {
        Some(e) => e.1 += ns,
        None => out.push((s, ns)),
    };
    let Some(r) = ring(slot) else {
        add(out, UNKNOWN, g1 - g0);
        return UNKNOWN;
    };
    let h = r.head.load(Acquire);
    let lo = h.saturating_sub(RN - 256);
    let mut next_t = g1;
    let mut i = h;
    while i > lo {
        i -= 1;
        let v = r.e[i % RN].load(Relaxed);
        let (t, s) = (v >> 8, (v & 0xff) as u8);
        let (a, b) = (t.max(g0), next_t.min(g1));
        if b > a {
            add(out, s, b - a);
        }
        next_t = t;
        if t <= g0 {
            return s;
        }
    }
    if next_t > g0 {
        add(out, UNKNOWN, next_t.min(g1) - g0);
    }
    UNKNOWN
}

// ---- queues and commits -------------------------------------------------------------------------
/// Per-queue ids: a small queue number, the app thread that last submitted to it, its submit thread.
pub struct QueueIds {
    id: AtomicU16,
    app: AtomicU16,
    qt: AtomicU16,
}
static NQUEUES: AtomicU16 = AtomicU16::new(0);
impl Default for QueueIds {
    fn default() -> Self {
        QueueIds { id: AtomicU16::new(NQUEUES.fetch_add(1, Relaxed)), app: AtomicU16::new(NO_SLOT), qt: AtomicU16::new(NO_SLOT) }
    }
}
impl QueueIds {
    /// ExecuteCommandLists (or Signal) from an app thread.
    #[inline]
    pub fn note_submitter(&self) {
        if on() {
            self.app.store(slot(), Relaxed);
        }
    }
    /// The queue's submit thread started.
    pub fn note_queue_thread(&self) {
        if on() {
            self.qt.store(slot(), Relaxed);
            mark(QT_IDLE);
        }
    }
    /// A commit is being made on this thread: its record for the feedback handler.
    pub fn commit_rec(&self) -> Option<Rec> {
        if !on() {
            return None;
        }
        let me = slot();
        // Present's own command buffer (the blit to the drawable) is committed inside the present call.
        // With M4DX_PRESENT_ASYNC it is committed on the queue's thread, in its Present op.
        let present = matches!(TL.with(|c| c.get().cur), s if s == IN_CALL + C_PRESENT || s == QT_PRESENT);
        let qt = self.qt.load(Relaxed);
        // On the queue's submit thread the work came from the queue's last submitter; anywhere else
        // (Present, or no submit thread) the committing thread is the app thread.
        let app = if me == qt { self.app.load(Relaxed) } else { me };
        Some(Rec { commit: now_ns(), q: self.id.load(Relaxed), app, qt: if me == qt { qt } else { NO_SLOT }, present })
    }
}

#[derive(Clone, Copy)]
pub struct Rec {
    commit: u64,
    q: u16,
    app: u16,
    qt: u16,
    present: bool,
}

struct Span {
    s: u64,
    e: u64,
    r: Rec,
}

struct Gap {
    ns: u64,
    q: u16,
    late_ns: i64,
    inflight: u32,
    after_present: bool,
    app: Vec<(u8, u64)>,
    qt: Vec<(u8, u64)>,
}

#[derive(Default)]
struct Win {
    gaps: u64,
    idle_ns: u64,
    small_ns: u64,
    busy_ns: u64,
    cpu_late: (u64, u64),
    gpu_wait: (u64, u64),
    frame: (u64, u64),
    mid: (u64, u64),
    app: Vec<(u8, u64)>,
    qt: Vec<(u8, u64)>,
    keys: std::collections::HashMap<(u8, u8, u8, bool), (u64, u64)>,
    inflight: [u64; 4],
    top: Vec<Gap>,
    overruns: u64,
    est_starts: u64,
    unknown_ns: u64,
}

struct Proc {
    pending: Vec<Span>,
    merged_end: u64,
    prev_present: bool,
    latest: u64,
    last_report: u64,
    presents_at_report: u64,
    /// GPU end of the last commit seen, per queue.
    qend: Vec<u64>,
    w: Win,
}
static PROC: Mutex<Option<Proc>> = Mutex::new(None);
const HOLD_NS: u64 = 60_000_000;

/// Commit feedback: the GPU start and end (seconds, host clock) of a commit made with `rec`.
pub fn feedback(rec: Rec, start: f64, end: f64) {
    if end <= 0.0 || (start > 0.0 && end < start) {
        return;
    }
    let e = (end * 1e9) as u64;
    let mut g = PROC.lock().unwrap_or_else(|e| e.into_inner());
    let p = g.get_or_insert_with(|| Proc {
        pending: Vec::new(),
        merged_end: 0,
        prev_present: false,
        latest: 0,
        last_report: now_ns(),
        presents_at_report: PRESENTS.load(Relaxed),
        qend: Vec::new(),
        w: Win::default(),
    });
    let qi = rec.q as usize;
    if p.qend.len() <= qi {
        p.qend.resize(qi + 1, 0);
    }
    // Metal sometimes reports GPUStartTime 0: for commits queued behind others (idlegaptest, slow
    // shader: 1 in 3), and for many commits that waited on an event (idlegaptest gpuwait). A queue runs its
    // commits in order, so such a commit started no earlier than the queue's previous end and its own commit:
    // take the later of the two. That's a lower bound on the start, so the idle measured is a lower bound
    // too; `unknown_ms` (the time between that bound and the commit's end, busy or idle) bounds the error.
    let s = if start > 0.0 {
        (start * 1e9) as u64
    } else {
        let s = p.qend[qi].max(rec.commit).min(e);
        p.w.est_starts += 1;
        p.w.unknown_ns += e - s;
        s
    };
    p.qend[qi] = p.qend[qi].max(e);
    if level() >= 3 {
        eprintln!("m4dx idle span: q{} commit={} start={:+.3}ms end={:+.3}ms present={}", rec.q, rec.commit, (s as f64 - rec.commit as f64) / 1e6, (e as f64 - rec.commit as f64) / 1e6, rec.present);
    }
    p.pending.push(Span { s, e, r: rec });
    p.latest = p.latest.max(e);
    if p.pending.len() > 64 || p.latest.saturating_sub(p.pending.iter().map(|x| x.s).min().unwrap_or(u64::MAX)) > 2 * HOLD_NS {
        process(p);
    }
    let now = now_ns();
    if now >= p.last_report + 2_000_000_000 {
        report(p, now);
    }
}

fn process(p: &mut Proc) {
    p.pending.sort_unstable_by_key(|x| x.s);
    let horizon = p.latest.saturating_sub(HOLD_NS);
    let n = p.pending.iter().position(|x| x.s >= horizon).unwrap_or(p.pending.len());
    let th = threshold_ns();
    for i in 0..n {
        let (s, e, r) = (p.pending[i].s, p.pending[i].e, p.pending[i].r);
        if p.merged_end > 0 && s > p.merged_end {
            let (g0, g1) = (p.merged_end, s);
            if g1 - g0 >= th {
                let inflight = p.pending[i..].iter().filter(|x| x.r.commit <= g0).count() as u32;
                gap(&mut p.w, g0, g1, &r, inflight, p.prev_present);
            } else {
                p.w.small_ns += g1 - g0;
            }
        }
        if p.merged_end == 0 || e > p.merged_end {
            p.w.busy_ns += e - s.max(p.merged_end);
            p.merged_end = e;
            p.prev_present = r.present;
        }
    }
    p.pending.drain(..n);
}

fn gap(w: &mut Win, g0: u64, g1: u64, next: &Rec, inflight: u32, after_present: bool) {
    let ns = g1 - g0;
    let mut app = Vec::new();
    let mut qt = Vec::new();
    walk(next.app, g0, g1, &mut app);
    if next.qt != NO_SLOT {
        walk(next.qt, g0, g1, &mut qt);
    }
    let dom = |v: &Vec<(u8, u64)>| v.iter().max_by_key(|e| e.1).map(|e| e.0).unwrap_or(UNKNOWN);
    let (da, dq) = (dom(&app), if next.qt == NO_SLOT { 254 } else { dom(&qt) });
    if da == UNKNOWN {
        w.overruns += 1;
    }
    let late = next.commit > g0;
    w.gaps += 1;
    w.idle_ns += ns;
    let add2 = |c: &mut (u64, u64)| {
        c.0 += 1;
        c.1 += ns;
    };
    add2(if late { &mut w.cpu_late } else { &mut w.gpu_wait });
    add2(if after_present { &mut w.frame } else { &mut w.mid });
    w.inflight[(inflight as usize).min(3)] += ns;
    for (s, t) in &app {
        acc(&mut w.app, *s, *t);
    }
    for (s, t) in &qt {
        acc(&mut w.qt, *s, *t);
    }
    add2(w.keys.entry((da, dq, inflight.min(3) as u8, late)).or_default());
    if level() >= 2 {
        w.top.push(Gap { ns, q: next.q, late_ns: next.commit as i64 - g0 as i64, inflight, after_present, app, qt });
        if w.top.len() > 64 {
            w.top.sort_unstable_by(|a, b| b.ns.cmp(&a.ns));
            w.top.truncate(12);
        }
    }
}

fn acc(v: &mut Vec<(u8, u64)>, s: u8, ns: u64) {
    match v.iter_mut().find(|e| e.0 == s) {
        Some(e) => e.1 += ns,
        None => v.push((s, ns)),
    }
}

fn ms(ns: u64) -> String {
    format!("{:.2}", ns as f64 / 1e6)
}

fn list(v: &mut [(u8, u64)], per: f64) -> String {
    v.sort_unstable_by(|a, b| b.1.cmp(&a.1));
    v.iter().take(8).map(|(s, t)| format!(" {}={:.3}", state_name(*s), *t as f64 / 1e6 / per)).collect()
}

fn report(p: &mut Proc, now: u64) {
    let win_ms = (now - p.last_report) as f64 / 1e6;
    p.last_report = now;
    let presents = PRESENTS.load(Relaxed);
    let frames = presents - p.presents_at_report;
    p.presents_at_report = presents;
    let mut w = std::mem::take(&mut p.w);
    if w.gaps == 0 && w.busy_ns == 0 {
        return;
    }
    let per = frames.max(1) as f64;
    let unit = if frames > 0 { "per_frame" } else { "per_window" };
    let mut line = format!(
        "m4dx idle: window={win_ms:.0}ms frames={frames} threshold_us={} gaps={} idle_ms={} busy_ms={} | {unit}: gaps={:.1} idle_ms={:.3} small_idle_ms={:.3} busy_ms={:.2}",
        threshold_ns() / 1000,
        w.gaps,
        ms(w.idle_ns),
        ms(w.busy_ns),
        w.gaps as f64 / per,
        w.idle_ns as f64 / 1e6 / per,
        w.small_ns as f64 / 1e6 / per,
        w.busy_ns as f64 / 1e6 / per
    );
    let c = |x: (u64, u64)| format!("{:.3}/{:.1}", x.1 as f64 / 1e6 / per, x.0 as f64 / per);
    line += &format!(" | cause cpu_late={} gpu_wait={} | where mid={} frame={}", c(w.cpu_late), c(w.gpu_wait), c(w.mid), c(w.frame));
    line += &format!(
        " | inflight 0={:.3} 1={:.3} 2={:.3} 3+={:.3}",
        w.inflight[0] as f64 / 1e6 / per,
        w.inflight[1] as f64 / 1e6 / per,
        w.inflight[2] as f64 / 1e6 / per,
        w.inflight[3] as f64 / 1e6 / per
    );
    line += " | app";
    line += &list(&mut w.app, per);
    if !w.qt.is_empty() {
        line += " | qt";
        line += &list(&mut w.qt, per);
    }
    let mut keys: Vec<_> = w.keys.into_iter().collect();
    keys.sort_unstable_by(|a, b| b.1.1.cmp(&a.1.1));
    line += " | top";
    for ((a, q, inf, late), (n, ns)) in keys.into_iter().take(8) {
        let qn = if q == 254 { "-".to_string() } else { state_name(q) };
        line += &format!(
            " [{}|{}|inflight={}{}|{}]={:.3}/{:.1}",
            state_name(a),
            qn,
            inf,
            if inf == 3 { "+" } else { "" },
            if late { "cpu_late" } else { "gpu_wait" },
            ns as f64 / 1e6 / per,
            n as f64 / per
        );
    }
    if w.est_starts > 0 {
        line += &format!(" | est_starts={:.1} unknown_ms={:.3}", w.est_starts as f64 / per, w.unknown_ns as f64 / 1e6 / per);
    }
    if w.overruns > 0 {
        line += &format!(" | ring_overruns={}", w.overruns);
    }
    eprintln!("{line}");
    if level() >= 2 {
        w.top.sort_unstable_by(|a, b| b.ns.cmp(&a.ns));
        for g in w.top.iter_mut().take(12) {
            eprintln!(
                "m4dx idle gap: {:.3}ms q{} commit{:+.3}ms inflight={} {} | app{} | qt{}",
                g.ns as f64 / 1e6,
                g.q,
                g.late_ns as f64 / 1e6,
                g.inflight,
                if g.after_present { "after_present" } else { "mid" },
                list(&mut g.app, 1.0),
                list(&mut g.qt, 1.0)
            );
        }
    }
}

/// Reports now (the replayer's window boundaries, and process exit paths that call stats::flush).
pub fn flush() {
    if !on() {
        return;
    }
    let mut g = PROC.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(p) = g.as_mut() {
        p.latest += HOLD_NS; // everything pending
        process(p);
        p.latest -= HOLD_NS;
        report(p, now_ns());
    }
}
