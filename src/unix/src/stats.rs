// SPDX-License-Identifier: LGPL-3.0-or-later
//! M4DX_STATS=1: CPU time spent in the layer's entry points, printed every 2 s to stderr
//! (`m4dx stats: <slot> n=<calls> ms=<total> max=<longest call>` per slot with calls in the window),
//! plus `gpu busy_ms=<GPU busy time> ms_per_frame=<busy / presents>` from commit feedback (union of the
//! commits' intervals; ` late_ms` of it came out of order; ` no_start` commits have no start time and aren't in it, roughly ` no_start_ms`), and the
//! render passes ended by kind (`pass_end`). With M4DX_STATS_GPUFREQ=1 also the GPU clock over the window
//! (`gpu_clock mhz=.. active=..% at_max=..% ctrl=..`, gpufreq.rs; research/gpu_perfstate.md).
//! M4DX_STATS=2 (or M4DX_STATS=1 with M4DX_STATS_OPS=1) also times every encoded opcode (`op_ms`). That
//! is an `Instant::now` pair around every record and draw (~2.6 ms CPU per frame on HZD), so it is
//! opt-in: speed runs (popcheck, gate.py) use M4DX_STATS=1 and must not pay it.
//! M4DX_STATS_CALLS=1 adds a census of the Metal calls made while encoding (`mtl_calls`, calls.rs).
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
pub const CLEARS_FOLDED: usize = 15; // count only: RTV/DSV clears that became a pass's Clear load action
// Pipeline creation, by phase (inside pso_graphics/pso_compute): DXBC->DXIL and DXIL rewrites, MSC
// cache file reads, MTLLibrary creation, Metal pipeline state creation (compiles on a Metal
// compiler-cache miss); and depth-format variants created at draw time (outside PSO creation, on the
// encoding thread).
pub const SHADER_REWRITE: usize = 16;
pub const MSC_CACHE_LOAD: usize = 17;
pub const MTL_LIBRARY: usize = 18;
pub const MTL_PIPELINE: usize = 19;
pub const PSO_VARIANT: usize = 20;
// M4DX_PSO_CACHE / M4DX_PSO_ARCHIVE (pso_cache.rs): Metal pipelines reused in-process (count), archive
// lookups (timed; a miss then compiles under mtl_pipeline), archive misses (count), archives written
// (timed, background threads).
pub const PSO_DEDUPE: usize = 21;
pub const PSO_ARCHIVE: usize = 22;
pub const PSO_ARCHIVE_MISS: usize = 23;
pub const PSO_ARCHIVE_STORE: usize = 24;
// Command-list encoding (timed): at Close on the app's thread; on the M4DX_ENCODE_ASYNC pool (or in a
// submit that took a queued job); ExecuteCommandLists waiting for its lists' encodes.
pub const ENCODE_CLOSE: usize = 25;
pub const ENCODE_ASYNC: usize = 26;
pub const ECL_WAIT: usize = 27;
// M4DX_ENCODE_ASYNC=queue: ops run on the queues' submit threads (encode + commit); Present and other
// queue users waiting for them.
pub const SUBMIT_THREAD: usize = 28;
pub const QUEUE_DRAIN: usize = 29;
pub const PASS_CARRIED: usize = 30; // count only: render passes continued across a list boundary
pub const QUEUE_CHUNKS: usize = 31; // count only: M4DX_QUEUE_CHUNK commits at a list boundary inside a call
pub const DONTCARE_LOAD: usize = 32; // count only: attachments (colour, depth, stencil) loaded with DontCare after a discard
pub const DONTCARE_STORE: usize = 33; // count only: attachments stored with DontCare before a discard
// M4DX_QUEUE_THREADS: chunks a helper thread encoded (count); the queue thread waiting for one (timed).
pub const QUEUE_PAR_CHUNKS: usize = 34;
pub const QUEUE_PAR_WAIT: usize = 35;
// M4DX_QUEUE_THREADS: helper chunks committed as encoded (their predicted start state was the actual
// one) / encoded again on the queue thread (count only).
pub const QUEUE_SPEC_HIT: usize = 36;
pub const QUEUE_SPEC_MISS: usize = 37;
// Timestamp queries: resolveCounterHeap calls (each stalls the GPU ~30-40 us, timestamps.rs) and
// ResolveQueryData copies deferred to the command buffer's end (count only).
pub const TS_RESOLVES: usize = 38;
pub const TS_DEFERRED_COPIES: usize = 39;
// ID3D12CommandQueue::Wait on the caller's thread (timed, the queue drain included); waits skipped because
// the value was already reached (count only, M4DX_WAIT_SKIP_REACHED).
pub const QUEUE_WAIT: usize = 40;
pub const WAIT_SKIPPED: usize = 41;
// M4DX_PSO_DEFER: Metal pipeline compiles queued (count only) / time first uses waited for one
// (pso_defer.rs); M4DX_PSO_STAGES: converted shaders reused from memory (count only, pipeline.rs).
pub const PSO_DEFERRED: usize = 42;
pub const PSO_DEFER_WAIT: usize = 43;
pub const STAGE_MEMO_HIT: usize = 44;
// Present (swapchain.rs): the synchronous Present waiting for the queue thread (part of queue_drain),
// CAMetalLayer nextDrawable (on whichever thread encodes the present), the present encode+commit when
// M4DX_PRESENT_ASYNC=1 runs it on the queue thread (part of submit_thread), and presents queued (count).
pub const PRESENT_DRAIN: usize = 45;
pub const DRAWABLE_WAIT: usize = 46;
pub const PRESENT_THREAD: usize = 47;
// M4DX_TS_MODE=cpu: CPU jobs run (READBACK values written by the CPU) and owed entries materialized
// into a query heap for a GPU reader (count only).
pub const TS_CPU_JOBS: usize = 48;
pub const TS_MATERIALIZED: usize = 49;
// On-CPU time (CLOCK_THREAD_CPUTIME_ID) of the queue threads' ops (submit_thread) and of the helpers'
// chunks (queue_par_chunks): their CPU cost without the time preempted or waiting.
pub const SUBMIT_THREAD_CPU: usize = 50;
pub const QUEUE_PAR_CPU: usize = 51;
// research/gpu_wait_contention.md. gpu_errors: commits whose feedback reported an error (count only).
// wait_gated: M4DX_WAIT_GATE queue Waits held on the queue's thread until the GPU could get past them (time = how long). wait_check_bad / wait_long (M4DX_WAIT_CHECK, count only):
// queue Waits the GPU went past with the fence below the value, and Waits that took over 1 s on the GPU.
pub const GPU_ERRORS: usize = 52;
pub const WAIT_GATED: usize = 53;
pub const WAIT_CHECK_BAD: usize = 54;
pub const WAIT_LONG: usize = 55;
// wait_unpromised (M4DX_WAIT_CHECK, count only): Waits encoded on the GPU for a value neither reached nor promised by
// an encoded GPU signal (only the CPU or a later Signal resolves them).
pub const WAIT_UNPROMISED: usize = 56;
// M4DX_TS_MODE=cpu with M4DX_QUEUE_THREADS > 1: helper chunks encoded again because a timestamp read in
// them saw other owed entries than in queue order (timestamps::spec_apply; count only).
pub const TS_SPEC_MISS: usize = 57;
// inpass_uav (count only): D3D12 barriers applied inside an open render pass (Sync::in_pass) that order render
// stages after render stages while a draw of the pass may access UAVs: Metal doesn't make one pixel's UAV
// writes visible to another pixel of a later draw through them (research/m3vm4_sync.md, `ip`).
// inpass_split (count only): M4DX_INPASS_SPLIT=1 ended the pass at such a barrier (after UAV writes), or at the
// first later draw that may write UAVs (after UAV reads only).
pub const INPASS_UAV: usize = 58;
pub const INPASS_SPLIT: usize = 59;
// EndQuery(TIMESTAMP) by what was open when it came (count only): the list's compute encoder, its render
// pass, the previous list's render pass carried into it, nothing. M4DX_TS_INLINE (timestamps.rs): ts_inline,
// stamps written inside that encoder; ts_next, at the start of the next encoder; ts_tail, in an encoder of
// their own (no encoder came after them in the command buffer). The rest are command-buffer-level stamps.
pub const TS_AT_COMPUTE: usize = 60;
pub const TS_AT_RENDER: usize = 61;
pub const TS_AT_CARRY: usize = 62;
pub const TS_AT_NONE: usize = 63;
pub const TS_INLINE: usize = 64;
pub const TS_NEXT: usize = 65;
pub const TS_TAIL: usize = 66;
// ts_kept (count only): of ts_inline, stamps in M4DX_ENC_FOLD's ExecuteCommandLists encoder, which stayed open.
pub const TS_KEPT: usize = 67;
// Events the app's queues encode (count only): shared_signals / shared_waits (MTLSharedEvent: the queue timeline
// after a commit, fence Signals and Waits), and with M4DX_GPU_EVENT=1 gpu_event_signals / gpu_event_waits (the
// fences' non-shared MTLEvents) and gpu_event_empty_commits (a Signal right after a Wait; crate::gpuevent).
pub const SHARED_SIGNALS: usize = 68;
pub const SHARED_WAITS: usize = 69;
pub const GPU_EVENT_SIGNALS: usize = 70;
pub const GPU_EVENT_WAITS: usize = 71;
pub const GPU_EVENT_EMPTY_COMMITS: usize = 72;
// Stereo (M4DX_STEREO with the SBS output on): GPU time of the present command buffer (stereo_present_gpu:
// the two-eye present pass, or reproject's compose) and of the UI cut's snapshot copies (stereo_snap_gpu).
pub const STEREO_PRESENT_GPU: usize = 73;
pub const STEREO_SNAP_GPU: usize = 74;
// M4DX_RT_COMPRESS (rtc.rs, count only): copies between a compressed RT+UAV texture and its ShaderWrite twin
// (entering or leaving UNORDERED_ACCESS on a texture the profile didn't predict), and twins created.
pub const RTC_COPIES: usize = 75;
pub const RTC_TWINS: usize = 76;
// M4DX_CLEAR_FOLD (queue.rs, count only): clear passes saved by batching clears into one pass (flush_clears),
// and pending clears handed on to the next command list.
pub const CLEARS_BATCHED: usize = 77;
pub const CLEARS_CARRIED: usize = 78;
// M4DX_QUEUE_THREADS (count only): encoders and queue barriers of helper chunks that were dropped and encoded again
// on the queue thread (QUEUE_SPEC_MISS, or DEFERRED). They are not in `encoders` / `barriers`, which count only
// what is committed (Held).
pub const SPEC_DROPPED_ENCODERS: usize = 79;
pub const SPEC_DROPPED_BARRIERS: usize = 80;
// M4DX_PRESENT_QUEUE (swapchain.rs, count only): presents after which the app queue got a GPU wait for the present
// queue to finish with the back buffer the app renders into next (not yet drawn when Present ran; the GPU stalls only if
// it still isn't when the GPU gets there), and SyncInterval-0 frames the present thread dropped for a newer one.
pub const PRESENT_BACKPRESSURE: usize = 81;
pub const PRESENT_DROPPED: usize = 82;
// M4DX_GPU_EVENT (count only): queue Waits before which the queue signalled its timeline and pending forwards on the
// GPU, because forwards of commits that hadn't reported were pending (Queue::flush_before_wait; the signals are in
// shared_signals).
pub const GPU_EVENT_WAIT_FLUSHES: usize = 83;
// Fences the app released (count only, device.rs Fence::release_waiters): fence_releases all of them,
// fence_release_deferred those with GPU signals still pending, whose waiters went only once those landed.
pub const FENCE_RELEASES: usize = 84;
pub const FENCE_RELEASE_DEFERRED: usize = 85;
// DLSS upscales run on Metal's temporal scaler (count only, upscale.rs).
pub const UPSCALES: usize = 86;
// M4DX_WAIT_GATE (gate.rs), count only unless said: how each queue Wait got to the GPU. gate_reached / gate_encoded: at once, the
// value was there / a GPU signal of it encoded. gate_released: on another queue's Signal of it on the GPU event (or an
// earlier one of its own), at once or after a hold. gate_refused_holding / gate_refused_ahead: held although such a Signal was called,
// because the signalling queue's thread was holding a Wait itself / wasn't, but had an unresolved one queued ahead of
// the Signal. gate_late_hold (count and time): a queue's thread held a Wait ahead of a Signal another queue's Wait had
// already been released to. gate_yielded: let go for an app thread blocked on the queue. All held: wait_gated.
pub const GATE_REACHED: usize = 87;
pub const GATE_ENCODED: usize = 88;
pub const GATE_RELEASED: usize = 89;
pub const GATE_REFUSED_HOLDING: usize = 90;
pub const GATE_REFUSED_AHEAD: usize = 91;
pub const GATE_LATE_HOLD: usize = 92;
pub const GATE_YIELDED: usize = 93;
/// Waits for the queue's own earlier work, at the first commit after a queue Wait (count only; Queue::order_across_wait).
pub const OWN_WAITS: usize = 94;
/// Queue Waits on a value the fence already had: not encoded (count only).
pub const WAITS_REACHED: usize = 95;
// Opening pipeline archive files (M4DX_PSO_ARCHIVE; pso_archive times only the creation from one), and time
// a pipeline creation waited for another thread making the same pipeline (counted only when it had to wait).
pub const PSO_ARCHIVE_OPEN: usize = 96;
pub const PSO_DEDUPE_WAIT: usize = 97;
// Count only: conversions hard-linked over from the path-and-mtime layout (they count
// as msc_cache_hit too).
pub const MSC_CACHE_LINKED: usize = 98;
// M4DX_TS_MERGE (count only): timestamps that took the previous one's slot, and ones held until their render pass ends.
pub const TS_REUSED: usize = 99;
pub const TS_HELD: usize = 100;
// M4DX_TUNE=1: chunks the queue thread kept from the helper (count only), by what became of the start state the helper would
// have got: right = work the helper could have done, wrong = work it would have done for nothing.
pub const TUNE_KEPT_RIGHT: usize = 101;
pub const TUNE_KEPT_WRONG: usize = 102;
/// Pipeline creations that ran at a raised thread priority (`M4DX_PSO_PRIO`).
pub const PSO_PRIO: usize = 103;
/// M4DX_RT_COMPRESS_SELF (count only): render passes whose draws may read a compressed target of the pass, and so drew into its second texture.
pub const RTC_SELF_PASSES: usize = 104;
/// Present queue: from the GPU end of a frame's last commit to the GPU end of its present pass (`present_gap`), and how many of
/// them were over 3 ms (count only): other work ran in between, so the picture is late by that much.
pub const PRESENT_GAP: usize = 105;
pub const PRESENT_GAP_LONG: usize = 106;
/// Present thread (count only): presents committed before the frame's work was done; M4DX_PRESENT_QUEUE=auto: presents taken the
/// default way because the Waits they are behind weren't known (`take_frame_waits`, `gate::ungated_open`).
pub const PRESENT_EARLY: usize = 107;
pub const PRESENT_AUTO_LATE: usize = 108;
const N_SLOTS: usize = 109;
const NAMES: [&str; N_SLOTS] = [
    "submit", "present", "pso_graphics", "pso_compute", "msc", "fence_wait", "queue_signal", "residency_commit", "encoders", "commits", "barriers",
    "msc_cache_hit", "lists", "parallel", "encoded_at_close", "clears_folded", "shader_rewrite", "msc_cache_load", "mtl_library", "mtl_pipeline",
    "pso_variant", "pso_dedupe", "pso_archive", "pso_archive_miss", "pso_archive_store", "encode_close", "encode_async", "ecl_wait", "submit_thread", "queue_drain", "pass_carried", "queue_chunks",
    "dontcare_load", "dontcare_store", "queue_par_chunks", "queue_par_wait", "queue_spec_hit", "queue_spec_miss", "ts_resolves", "ts_deferred_copies", "queue_wait", "wait_skipped",
    "pso_deferred", "pso_defer_wait", "stage_memo_hit",
    "present_drain", "drawable_wait", "present_thread", "ts_cpu_jobs", "ts_materialized", "submit_thread_cpu", "queue_par_cpu",
    "gpu_errors", "wait_gated", "wait_check_bad", "wait_long", "wait_unpromised", "ts_spec_miss", "inpass_uav", "inpass_split",
    "ts_at_compute", "ts_at_render", "ts_at_carry", "ts_at_none", "ts_inline", "ts_next", "ts_tail", "ts_kept",
    "shared_signals", "shared_waits", "gpu_event_signals", "gpu_event_waits", "gpu_event_empty_commits",
    "stereo_present_gpu", "stereo_snap_gpu", "rtc_copies", "rtc_twins", "clears_batched", "clears_carried",
    "spec_dropped_encoders", "spec_dropped_barriers", "present_backpressure", "present_dropped",
    "gpu_event_wait_flushes", "fence_releases", "fence_release_deferred", "upscales",
    "gate_reached", "gate_encoded", "gate_released", "gate_refused_holding", "gate_refused_ahead", "gate_late_hold", "gate_yielded",
    "own_waits", "waits_reached",
    "pso_archive_open", "pso_dedupe_wait", "msc_cache_linked",
    "ts_reused", "ts_held",
    "tune_kept_right", "tune_kept_wrong", "pso_prio", "rtc_self_passes",
    "present_gap", "present_gap_long", "present_early", "present_auto_late",
];

struct Slot {
    n: AtomicU64,
    ns: AtomicU64,
    max: AtomicU64,
}
#[allow(clippy::declare_interior_mutable_const)]
const ZERO: Slot = Slot { n: AtomicU64::new(0), ns: AtomicU64::new(0), max: AtomicU64::new(0) };
static SLOTS: [Slot; N_SLOTS] = [ZERO; N_SLOTS];
static LAST: AtomicU64 = AtomicU64::new(0);

fn start() -> Option<&'static Instant> {
    static T0: OnceLock<Option<Instant>> = OnceLock::new();
    T0.get_or_init(|| {
        crate::env_on("M4DX_STATS").then(|| {
            crate::gpufreq::enabled(); // M4DX_STATS_GPUFREQ: first sample (baseline of the first window)
            Instant::now()
        })
    })
    .as_ref()
}

pub fn enabled() -> bool {
    start().is_some()
}

/// Per-opcode CPU timers (`op_ms`): M4DX_STATS=2, or M4DX_STATS_OPS=1 next to M4DX_STATS.
pub fn ops_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let set = |k: &str| std::env::var(k).is_ok_and(|v| !v.is_empty() && v != "0");
        enabled() && (std::env::var("M4DX_STATS").is_ok_and(|v| v.trim().parse::<u32>().is_ok_and(|n| n >= 2)) || set("M4DX_STATS_OPS"))
    })
}

pub fn count(slot: usize, n: u64) {
    if enabled() && !hold(|h| h.n.push((slot, n))) {
        SLOTS[slot].n.fetch_add(n, Relaxed);
    }
}

/// The counts of a speculative encode (an M4DX_QUEUE_THREADS helper's chunk), held on its thread between
/// `hold_begin` and `hold_take` instead of being counted: `apply` counts them when the chunk is committed as
/// encoded; a chunk encoded again from another start state drops them, so `encoders`, `barriers`,
/// `barrier_kinds`, `cenc`, `cfold` and `pass_end` describe the work committed (the CPU timings still count
/// both encodes).
#[derive(Default)]
pub struct Held {
    n: Vec<(usize, u64)>,
    kinds: Vec<(&'static str, u64, u64)>,
    cenc: Vec<(&'static str, &'static str)>,
    cfold: Vec<&'static str>,
    ends: Vec<u32>,
}

thread_local! {
    static HELD: std::cell::RefCell<Option<Held>> = const { std::cell::RefCell::new(None) };
}

/// Adds to this thread's held counts, if it holds them.
fn hold(f: impl FnOnce(&mut Held)) -> bool {
    HELD.with(|h| h.borrow_mut().as_mut().map(f).is_some())
}

pub fn hold_begin() {
    if enabled() {
        HELD.with(|h| *h.borrow_mut() = Some(Held::default()));
    }
}

pub fn hold_take() -> Held {
    HELD.with(|h| h.borrow_mut().take()).unwrap_or_default()
}

impl Held {
    /// The held count of `slot`.
    pub fn get(&self, slot: usize) -> u64 {
        self.n.iter().filter(|(s, _)| *s == slot).map(|(_, n)| n).sum()
    }

    /// The chunk was committed: count it.
    pub fn apply(self) {
        if !enabled() {
            return;
        }
        for (slot, n) in self.n {
            count(slot, n);
        }
        for (k, a, b) in self.kinds {
            barrier_kind(k, a, b);
        }
        for (prev, src) in self.cenc {
            *CENC.lock().unwrap().get_or_insert_with(Default::default).entry((prev, src)).or_default() += 1;
        }
        for src in self.cfold {
            enc_fold(src);
        }
        for op in self.ends {
            pass_end(op);
        }
    }

    /// The chunk was dropped: only how much was thrown away.
    pub fn drop_counts(self) {
        count(SPEC_DROPPED_ENCODERS, self.get(ENCODERS));
        count(SPEC_DROPPED_BARRIERS, self.get(BARRIERS));
    }
}

/// Barriers by emitting site and stage pair (after>before, MTLStages bits), printed as `barrier_kinds`.
static KINDS: std::sync::Mutex<Option<std::collections::HashMap<(&'static str, u64, u64), u64>>> = std::sync::Mutex::new(None);

pub fn barrier_kind(kind: &'static str, after: u64, before: u64) {
    if enabled() && !hold(|h| h.kinds.push((kind, after, before))) {
        *KINDS.lock().unwrap().get_or_insert_with(Default::default).entry((kind, after, before)).or_default() += 1;
    }
}

/// Compute encoders opened in a command buffer, by source and by what the command buffer's previous
/// encoder was (another compute encoder's source, `R` a render encoder, `-` none): printed as
/// `cenc prev>src=n` (M4DX_ENC_FOLD's census; research/fix_encfold.md). Encoders a fold kept open
/// instead (`cfold src=n`).
static CENC: std::sync::Mutex<Option<std::collections::HashMap<(&'static str, &'static str), u64>>> = std::sync::Mutex::new(None);
static CFOLD: std::sync::Mutex<Option<std::collections::HashMap<&'static str, u64>>> = std::sync::Mutex::new(None);
thread_local! {
    /// (command buffer, source of its last encoder).
    static LAST_ENC: std::cell::Cell<(usize, &'static str)> = const { std::cell::Cell::new((0, "-")) };
}

/// An encoder opens in command buffer `cb` (its address): `src` names a compute encoder's source, `R` a
/// render encoder.
pub fn enc_open(cb: usize, src: &'static str) {
    if !enabled() {
        return;
    }
    let (last, prev) = LAST_ENC.with(|c| c.replace((cb, src)));
    if src != "R" {
        let prev = if last == cb { prev } else { "-" };
        if hold(|h| h.cenc.push((prev, src))) {
            return;
        }
        *CENC.lock().unwrap().get_or_insert_with(Default::default).entry((prev, src)).or_default() += 1;
    }
}

/// Work of `src` went into the open compute encoder instead of an encoder of its own (M4DX_ENC_FOLD).
pub fn enc_fold(src: &'static str) {
    if enabled() && !hold(|h| h.cfold.push(src)) {
        *CFOLD.lock().unwrap().get_or_insert_with(Default::default).entry(src).or_default() += 1;
    }
}

/// GPU busy time: the union of the commits' GPU intervals from commit feedback (seconds, host clock), whatever the order it comes in.
/// Metal holds feedback back while a later queue Wait is open and runs handlers on several threads, so a commit can report
/// long after others that ended later.
struct Busy {
    /// The time covered so far, disjoint and sorted, in ns: the newest `KEEP` pieces.
    seen: std::collections::VecDeque<(u64, u64)>,
    /// What lies before it counts as covered: the end of the last piece forgotten.
    floor: u64,
    /// Newly covered since the last report.
    ns: u64,
    /// The part of `ns` before an end already seen: what counting only the time after the last end would miss.
    late_ns: u64,
    /// Commits Metal gave no start time for (idle.rs) since the last report. They aren't in `ns`.
    no_start: u64,
    /// The time not covered yet right before their ends: roughly this much of it is missing (it only sees the last gap) from `ns`.
    no_start_ns: u64,
}

/// Touching pieces are joined, so this many gaps between commits have to come before anything is forgotten (seconds of a game).
const KEEP: usize = 4096;
static GPU: std::sync::Mutex<Busy> = std::sync::Mutex::new(Busy::new());

impl Busy {
    const fn new() -> Busy {
        Busy { seen: std::collections::VecDeque::new(), floor: 0, ns: 0, late_ns: 0, no_start: 0, no_start_ns: 0 }
    }

    fn add(&mut self, start: u64, end: u64) {
        let (s, e) = (start.max(self.floor), end);
        if e <= s {
            return;
        }
        let last = self.seen.back().map_or(self.floor, |x| x.1);
        // The pieces that touch [s, e]: a..b.
        let a = self.seen.partition_point(|x| x.1 < s);
        let (mut b, mut covered, mut join) = (a, 0, (s, e));
        while let Some(&(x, y)) = self.seen.get(b).filter(|x| x.0 <= e) {
            covered += y.min(e) - x.max(s);
            join = (join.0.min(x), join.1.max(y));
            b += 1;
        }
        if b > a {
            self.seen[a] = join;
            self.seen.drain(a + 1..b);
        } else {
            self.seen.insert(a, join);
        }
        let new = e - s - covered;
        self.ns += new;
        self.late_ns += new - e.saturating_sub(s.max(last));
        if self.seen.len() > KEEP {
            self.floor = self.seen.pop_front().map_or(self.floor, |x| x.1);
        }
    }

    fn add_without_start(&mut self, end: u64) {
        self.no_start += 1;
        let before = self.seen.partition_point(|x| x.0 < end);
        let covered = if before > 0 { self.seen[before - 1].1 } else { self.floor };
        if covered > 0 {
            self.no_start_ns += end.saturating_sub(covered);
        }
    }
}

pub fn gpu_span(start: f64, end: f64) {
    if !enabled() || !(end > start) {
        return;
    }
    let (s, e) = ((start * 1e9) as u64, (end * 1e9) as u64);
    let mut g = GPU.lock().unwrap();
    if start > 0.0 { g.add(s, e) } else { g.add_without_start(e) }
}

/// GPU ends of the last commits, and presents whose frame hasn't reported yet (feedback comes in any order across queues).
struct Gaps {
    ends: std::collections::VecDeque<(usize, u64, u64)>,
    presents: std::collections::VecDeque<(usize, u64, u64)>,
}

impl Gaps {
    /// Commit `value` of `queue` ended at `end` (ns). Returns the gaps of the presents that waited for it.
    fn commit(&mut self, queue: usize, value: u64, end: u64) -> Vec<u64> {
        if self.ends.len() >= 512 {
            self.ends.pop_front();
        }
        self.ends.push_back((queue, value, end));
        let mut out = Vec::new();
        self.presents.retain(|&(q, v, e)| {
            let hit = (q, v) == (queue, value);
            if hit {
                out.push(e.saturating_sub(end));
            }
            !hit
        });
        out
    }

    /// The present of the frame that ends with commit `value` of `queue` ended at `end`: its gap, if that commit has reported.
    fn present(&mut self, queue: usize, value: u64, end: u64) -> Option<u64> {
        if let Some(&(_, _, e)) = self.ends.iter().rev().find(|&&(q, v, _)| (q, v) == (queue, value)) {
            return Some(end.saturating_sub(e));
        }
        if self.presents.len() >= 16 {
            self.presents.pop_front();
        }
        self.presents.push_back((queue, value, end));
        None
    }
}

static GAPS: std::sync::Mutex<Gaps> = std::sync::Mutex::new(Gaps { ends: std::collections::VecDeque::new(), presents: std::collections::VecDeque::new() });

/// From the commit feedback, M4DX_STATS only: commit `value` of `queue` ended at `end` (seconds, 0: unknown). `after`: it is the
/// present pass of the frame whose last commit is `after` (queue, value).
pub fn gpu_end(queue: usize, value: u64, end: f64, after: Option<(usize, u64)>) {
    if !enabled() || end <= 0.0 {
        return;
    }
    let end = (end * 1e9) as u64;
    let mut g = GAPS.lock().unwrap_or_else(|e| e.into_inner());
    let gaps = match after {
        Some((q, v)) => g.present(q, v, end).into_iter().collect(),
        None => g.commit(queue, value, end),
    };
    drop(g);
    for ns in gaps {
        add_time(PRESENT_GAP, ns);
        if ns > 3_000_000 {
            count(PRESENT_GAP_LONG, 1);
        }
    }
}

/// Adds a measured time to a timed slot.
pub fn add_time(slot: usize, ns: u64) {
    let Some(t0) = start() else { return };
    let s = &SLOTS[slot];
    s.n.fetch_add(1, Relaxed);
    s.ns.fetch_add(ns, Relaxed);
    s.max.fetch_max(ns, Relaxed);
    report(t0);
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

/// `timed`, also adding the calling thread's CPU time to `cpu_slot`.
pub fn timed_cpu<R>(slot: usize, cpu_slot: usize, f: impl FnOnce() -> R) -> R {
    if start().is_none() {
        return f();
    }
    let (c0, k0) = (thread_cpu_ns(), thread_counts());
    let r = timed(slot, f);
    if slot == SUBMIT_THREAD {
        let k = thread_counts();
        SUBMIT_COUNTS[0].fetch_add(k[0].saturating_sub(k0[0]), Relaxed);
        SUBMIT_COUNTS[1].fetch_add(k[1].saturating_sub(k0[1]), Relaxed);
    }
    let s = &SLOTS[cpu_slot];
    s.n.fetch_add(1, Relaxed);
    s.ns.fetch_add(thread_cpu_ns().saturating_sub(c0), Relaxed);
    r
}

/// Instructions and cycles of the queue threads' ops (submit_thread), printed as `submit_kinstr` and `submit_kcyc`.
static SUBMIT_COUNTS: [AtomicU64; 2] = [ZERO_N; 2];

/// The calling thread's (instructions, cycles) so far: libsystem_kernel's thread_selfcounts, looked up at run time; zeros
/// where it is missing. Unlike the CPU time, the instruction count hardly depends on what else the Mac is doing.
fn thread_counts() -> [u64; 2] {
    type F = unsafe extern "C" fn(i32, *mut u64, usize) -> i32;
    static SYM: OnceLock<Option<F>> = OnceLock::new();
    let f = SYM.get_or_init(|| {
        let lib = libloading::os::unix::Library::this();
        unsafe { lib.get::<F>(b"thread_selfcounts\0") }.ok().map(|s| *s)
    });
    let mut c = [0u64; 2];
    match f {
        Some(f) if unsafe { f(1, c.as_mut_ptr(), 16) } == 0 => c,
        _ => [0; 2],
    }
}

/// The calling thread's user + system CPU time in ns (THREAD_EXTENDED_INFO). Not
/// clock_gettime(CLOCK_THREAD_CPUTIME_ID): under Rosetta that returns 24 MHz ticks as nanoseconds.
pub fn thread_cpu_ns() -> u64 {
    #[repr(C)]
    struct ThreadExtendedInfo {
        user_ns: u64,
        system_ns: u64,
        rest: [i32; 8],
        name: [u8; 64],
    }
    unsafe extern "C" {
        fn pthread_self() -> usize;
        fn pthread_mach_thread_np(t: usize) -> u32;
        fn thread_info(thread: u32, flavor: i32, info: *mut ThreadExtendedInfo, count: *mut u32) -> i32;
    }
    const THREAD_EXTENDED_INFO: i32 = 5;
    let mut i = ThreadExtendedInfo { user_ns: 0, system_ns: 0, rest: [0; 8], name: [0; 64] };
    let mut n = (size_of::<ThreadExtendedInfo>() / 4) as u32;
    if unsafe { thread_info(pthread_mach_thread_np(pthread_self()), THREAD_EXTENDED_INFO, &mut i, &mut n) } != 0 {
        return 0;
    }
    i.user_ns + i.system_ns
}

fn report(t0: &Instant) {
    let now = t0.elapsed().as_millis() as u64;
    let last = LAST.load(Relaxed);
    if now < last + 2000 || LAST.compare_exchange(last, now, Relaxed, Relaxed).is_err() {
        return;
    }
    write_report(now, last);
}

/// Writes the report now and starts a new period (the replayer's window boundaries).
pub fn flush() {
    crate::idle::flush();
    if let Some(t0) = start() {
        let now = t0.elapsed().as_millis() as u64;
        let last = LAST.swap(now, Relaxed);
        write_report(now, last);
    }
}

fn write_report(now: u64, last: u64) {
    let mut line = format!("m4dx stats: t={:.1}s window={}ms", now as f64 / 1e3, now - last);
    let presents = SLOTS[PRESENT].n.load(Relaxed);
    let (gpu_ns, late_ns, no_start, no_start_ns) = {
        use std::mem::take;
        let mut g = GPU.lock().unwrap();
        (take(&mut g.ns), take(&mut g.late_ns), take(&mut g.no_start), take(&mut g.no_start_ns))
    };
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
    for (c, name) in SUBMIT_COUNTS.iter().zip(["submit_kinstr", "submit_kcyc"]) {
        let n = (c.swap(0, Relaxed) as i64).max(0) / 1000;
        if n > 0 {
            line += &format!(" | {name} n={n}");
        }
    }
    if let Some(k) = KINDS.lock().unwrap().take() {
        let mut v: Vec<_> = k.into_iter().collect();
        v.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        line += " | barrier_kinds";
        for ((kind, a, b), n) in v {
            line += &format!(" {kind}:{a:#x}>{b:#x}={n}");
        }
    }
    if let Some(k) = CENC.lock().unwrap().take() {
        let mut v: Vec<_> = k.into_iter().collect();
        v.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        line += " | cenc";
        for ((prev, src), n) in v {
            line += &format!(" {prev}>{src}={n}");
        }
    }
    if let Some(k) = CFOLD.lock().unwrap().take() {
        let mut v: Vec<_> = k.into_iter().collect();
        v.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        line += " | cfold";
        for (src, n) in v {
            line += &format!(" {src}={n}");
        }
    }
    // GPU busy time in the window, and per presented frame (what a speed gate should compare when
    // the CPU or vsync limits presented fps).
    if gpu_ns > 0 {
        line += &format!(" | gpu busy_ms={:.1}", gpu_ns as f64 / 1e6);
        if presents > 0 {
            line += &format!(" ms_per_frame={:.2}", gpu_ns as f64 / 1e6 / presents as f64);
        }
        line += &format!(" late_ms={:.1} no_start={no_start} no_start_ms={:.1}", late_ns as f64 / 1e6, no_start_ns as f64 / 1e6);
    }
    // MTLSharedEvents alive now and at most so far (evcount.rs: Metal's limit), and the app's fences among them.
    let (live, peak) = crate::evcount::EVENTS.get();
    line += &format!(" | shared_events live={live} peak={peak} fences={}", crate::device::FENCES_LIVE.load(Relaxed));
    // M4DX_STATS_GPUFREQ: the GPU clock (DVFS state) over the window (gpufreq.rs).
    line += &crate::gpufreq::report();
    // M4DX_STATS_CALLS: Metal calls made while encoding, by kind (calls.rs).
    line += &crate::calls::report();
    // Render passes ended, by the command that ended them (most frequent first).
    let mut ends: Vec<(u64, usize)> = PASS_ENDS.iter().enumerate().map(|(i, c)| (c.swap(0, Relaxed), i)).filter(|e| e.0 > 0).collect();
    if !ends.is_empty() {
        ends.sort_unstable_by(|a, b| b.cmp(a));
        line += " | pass_end";
        for (n, i) in ends {
            line += &format!(" {}={}", pass_end_name(i as u32), n);
        }
    }
    // CPU time inside submit by opcode (inclusive of encoder opens/ends they trigger), then the
    // Metal encoder opens/ends on their own (already included in the opcodes' time).
    let mut ops: Vec<(u64, u64, usize)> =
        OP_NS.iter().zip(OP_N.iter()).enumerate().map(|(i, (t, c))| (t.swap(0, Relaxed), c.swap(0, Relaxed), i)).filter(|e| e.1 > 0).collect();
    if !ops.is_empty() {
        ops.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        line += " | op_ms";
        for (ns, n, i) in ops {
            let name = match i as u32 {
                OP_RENDER_OPEN => "(render_open)".to_string(),
                OP_DRAW_STATE => "(draw_state)".to_string(),
                OP_DRAW_BIND => "(draw_bind)".to_string(),
                OP_DRAW_CALL => "(draw_call)".to_string(),
                OP_ENCODER_END => "(encoder_end)".to_string(),
                OP_LIST_END => "list_end".to_string(),
                op if (OP_QUERY_KIND..OP_QUERY_KIND + 16).contains(&op) => match op - OP_QUERY_KIND {
                    crate::wire::M4DX_QUERY_TIMESTAMP => "query_timestamp".to_string(),
                    crate::wire::M4DX_QUERY_OCCLUSION_BEGIN => "query_occl_begin".to_string(),
                    crate::wire::M4DX_QUERY_OCCLUSION_END => "query_occl_end".to_string(),
                    crate::wire::M4DX_QUERY_BINARY_END => "query_binary_end".to_string(),
                    crate::wire::M4DX_QUERY_ZERO => "query_zero".to_string(),
                    k => format!("query_kind{k}"),
                },
                op => pass_end_name(op),
            };
            line += &format!(" {}={:.1}/{}", name, ns as f64 / 1e6, n);
        }
    }
    eprintln!("{line}");
}

/// Pseudo-opcodes for op_time: a draw's state sets (pipeline, depth-stencil, raster, viewports,
/// scissors), its bindings (vertex buffers, root arguments, argument table) and the Metal draw
/// call; a render encoder created, an encoder ended (all nested in an opcode's time); and the
/// list's final encoder end.
/// WRITE_QUERY by kind: OP_QUERY_KIND + M4DX_QUERY_*.
pub const OP_QUERY_KIND: u32 = 40;
pub const OP_DRAW_STATE: u32 = 56;
pub const OP_DRAW_BIND: u32 = 57;
pub const OP_DRAW_CALL: u32 = 58;
pub const OP_RENDER_OPEN: u32 = 59;
pub const OP_ENCODER_END: u32 = 60;
pub const OP_LIST_END: u32 = 61;
static OP_NS: [AtomicU64; 64] = [ZERO_N; 64];
static OP_N: [AtomicU64; 64] = [ZERO_N; 64];

/// Adds the time since `t` (from `enabled().then(Instant::now)`) to `op`.
pub fn lap(t: Option<Instant>, op: u32) {
    if let Some(t) = t {
        op_time(op, t.elapsed().as_nanos() as u64);
    }
}

/// Adds `ns` of CPU time to an opcode (an M4DX_OP_* or OP_*).
pub fn op_time(op: u32, ns: u64) {
    if ops_enabled() {
        let i = op.min(63) as usize;
        OP_NS[i].fetch_add(ns, Relaxed);
        OP_N[i].fetch_add(1, Relaxed);
    }
}

/// Reasons beside opcodes: a draw whose pipeline/RT set needs other attachments; end of the list.
pub const PASS_END_ATTACHMENTS: u32 = 62;
pub const PASS_END_LIST: u32 = 63;
#[allow(clippy::declare_interior_mutable_const)]
const ZERO_N: AtomicU64 = AtomicU64::new(0);
static PASS_ENDS: [AtomicU64; 64] = [ZERO_N; 64];

/// Counts a render pass ended while encoding `op` (an M4DX_OP_* or PASS_END_*).
pub fn pass_end(op: u32) {
    if enabled() && !hold(|h| h.ends.push(op)) {
        PASS_ENDS[op.min(63) as usize].fetch_add(1, Relaxed);
    }
}

pub fn pass_end_name(op: u32) -> String {
    use crate::wire::*;
    let n = match op {
        PASS_END_ATTACHMENTS => "draw_new_attachments",
        PASS_END_LIST => "end_of_list",
        M4DX_OP_BARRIER => "barrier",
        M4DX_OP_CLEAR_RTV => "clear_rtv",
        M4DX_OP_CLEAR_DSV => "clear_dsv",
        M4DX_OP_SET_RENDER_TARGETS => "set_rts",
        M4DX_OP_SET_PIPELINE => "set_pipeline",
        M4DX_OP_DRAW => "draw",
        M4DX_OP_DRAW_INDEXED => "draw_indexed",
        M4DX_OP_DISPATCH => "dispatch",
        M4DX_OP_COPY_BUFFER => "copy_buffer",
        M4DX_OP_COPY_BUFFER_TO_TEXTURE => "copy_b2t",
        M4DX_OP_COPY_TEXTURE_TO_BUFFER => "copy_t2b",
        M4DX_OP_COPY_TEXTURE => "copy_texture",
        M4DX_OP_WRITE_QUERY => "query",
        M4DX_OP_EXECUTE_INDIRECT => "execute_indirect",
        M4DX_OP_CLEAR_UAV => "clear_uav",
        M4DX_OP_RESOLVE => "resolve",
        M4DX_OP_UPSCALE => "upscale",
        M4DX_OP_WRITE_IMMEDIATE => "write_immediate",
        M4DX_OP_SET_PREDICATION => "predication",
        M4DX_OP_SO_SET_TARGETS => "so_targets",
        M4DX_OP_SET_VIEWPORTS => "set_viewports",
        M4DX_OP_SET_SCISSORS => "set_scissors",
        M4DX_OP_SET_TOPOLOGY => "set_topology",
        M4DX_OP_SET_VERTEX_BUFFERS => "set_vbs",
        M4DX_OP_SET_ROOT_SIGNATURE => "set_root_sig",
        M4DX_OP_SET_DESCRIPTOR_HEAPS => "set_heaps",
        M4DX_OP_SET_ROOT_TABLE => "root_table",
        M4DX_OP_SET_ROOT_DESCRIPTOR => "root_desc",
        M4DX_OP_SET_ROOT_CONSTANTS => "root_consts",
        M4DX_OP_SET_INDEX_BUFFER => "set_ib",
        M4DX_OP_SET_BLEND_FACTOR => "blend_factor",
        M4DX_OP_SET_STENCIL_REF | M4DX_OP_SET_STENCIL_REFS => "stencil_ref",
        M4DX_OP_SET_DEPTH_BIAS => "depth_bias",
        _ => return format!("op{op}"),
    };
    n.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The length of the union, from all intervals at once.
    fn union(v: &[(u64, u64)]) -> u64 {
        let mut v = v.to_vec();
        v.sort_unstable();
        let (mut sum, mut end) = (0, 0);
        for (s, e) in v {
            sum += e.saturating_sub(s.max(end));
            end = end.max(e);
        }
        sum
    }

    /// Only the time after the last end, as it was counted until 2026-12-25.
    fn after_last_end(v: &[(u64, u64)]) -> u64 {
        let (mut sum, mut end) = (0, 0);
        for &(s, e) in v {
            sum += e.saturating_sub(s.max(end));
            end = end.max(e);
        }
        sum
    }

    fn busy(v: &[(u64, u64)]) -> Busy {
        let mut b = Busy::new();
        v.iter().for_each(|&(s, e)| b.add(s, e));
        b
    }

    #[test]
    fn a_late_report_counts() {
        // One queue's commit in a gap of the other's, reported last.
        let v = [(100, 200), (300, 400), (190, 310)];
        assert_eq!((busy(&v).ns, busy(&v).late_ns, after_last_end(&v)), (300, 100, 200));
        // Twice the same, inside, touching, empty.
        assert_eq!(busy(&[(100, 200), (100, 200), (120, 150), (200, 250), (90, 100), (300, 300)]).ns, 160);
    }

    /// Three queues with gaps and overlaps; feedback in order, a little late, or one queue's held back for a long time.
    #[test]
    fn busy_time_is_the_union_in_any_order() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let mut missed = 0;
        for round in 0..300 {
            let mut v = Vec::new(); // (when it is reported, interval)
            for q in 0..3 {
                let mut t = 1_000_000 + rnd(1000);
                for _ in 0..200 {
                    let s = t + if rnd(2) == 0 { rnd(400) } else { 0 };
                    t = s + 1 + rnd(300);
                    let held = [0, rnd(500), if q == 0 { 20_000 } else { 0 }][round % 3];
                    v.push((t + held, (s, t)));
                }
            }
            v.sort_unstable();
            let v: Vec<_> = v.into_iter().map(|x| x.1).collect();
            let b = busy(&v);
            assert_eq!(b.ns, union(&v), "round {round}");
            assert_eq!(b.ns - b.late_ns, after_last_end(&v), "round {round}");
            assert!(b.seen.iter().zip(b.seen.iter().skip(1)).all(|(a, b)| a.1 < b.0));
            missed += b.late_ns;
        }
        assert!(missed > 0);
    }

    #[test]
    fn it_forgets_only_the_oldest_and_never_counts_twice() {
        let mut b = Busy::new();
        let n = 3 * KEEP as u64;
        (1..=n).for_each(|k| b.add(k * 10, k * 10 + 5));
        assert_eq!((b.seen.len(), b.ns), (KEEP, n * 5));
        b.add(0, n * 10 + 5); // fills the gaps still known, and what is forgotten counts as covered
        assert_eq!(b.ns, n * 5 + KEEP as u64 * 5);
    }

    #[test]
    fn commits_without_a_start_are_told_apart() {
        let mut b = busy(&[(100, 200), (300, 400)]);
        b.add_without_start(250); // 50 since the last covered time
        b.add_without_start(350); // covered
        assert_eq!((b.ns, b.no_start, b.no_start_ns), (200, 2, 50));
    }
}

#[cfg(test)]
mod slot_tests {
    use super::*;

    #[test]
    fn present_gaps_in_any_order_of_feedback() {
        let mut g = Gaps { ends: Default::default(), presents: Default::default() };
        assert!(g.commit(1, 7, 1000).is_empty());
        assert_eq!(g.present(1, 7, 1500), Some(500));
        // The present reports first; another queue's commit of the same value isn't the frame's.
        assert_eq!(g.present(1, 8, 3000), None);
        assert!(g.commit(2, 8, 2000).is_empty());
        assert_eq!(g.commit(1, 8, 2900), vec![100]);
        assert!(g.commit(1, 8, 2900).is_empty());
    }

    /// The slot constants and NAMES are two lists: two branches that each add a counter can merge into code that compiles
    /// but uses a slot twice or prints a counter under another's name.
    #[test]
    fn every_slot_has_one_constant_and_its_name() {
        let src = include_str!("stats.rs");
        let slots = src.split("\nconst N_SLOTS").next().unwrap();
        let mut by_slot: Vec<Option<&str>> = vec![None; N_SLOTS];
        for l in slots.lines().filter_map(|l| l.strip_prefix("pub const ")) {
            let Some((name, n)) = l.split_once(": usize = ") else { continue };
            let n: usize = n.split(';').next().unwrap().parse().unwrap();
            assert!(n < N_SLOTS, "{name} = {n}, but N_SLOTS is {N_SLOTS}");
            assert!(by_slot[n].is_none(), "slot {n} is used by {} and {name}", by_slot[n].unwrap());
            by_slot[n] = Some(name);
        }
        for (n, c) in by_slot.iter().enumerate() {
            let Some(c) = *c else {
                assert_eq!(NAMES[n], "", "slot {n} has no constant");
                continue;
            };
            let want = if c == "RESIDENCY" { "residency_commit".into() } else { c.to_lowercase() };
            assert_eq!(NAMES[n], want, "NAMES[{n}] is not {c}'s name");
        }
    }
}
