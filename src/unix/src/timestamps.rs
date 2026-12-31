// SPDX-License-Identifier: LGPL-3.0-or-later
//! GPU timestamps for D3D12 timestamp queries: a device-wide Metal 4 counter heap used as a ring.
//!
//! The default is cpu mode (below). Without it (`M4DX_TS_MODE=cb`, the default until 2026-12-07):
//! EndQuery(TIMESTAMP) writes a slot at command-buffer level (Metal captures it after all earlier
//! work in the command buffer completes, as D3D12 does). Getting the value out costs a
//! `resolveCounterHeap` call, and each call stalls the GPU for about 30-40 us wherever it sits
//! (bench/kickbench.m, #222); HZD makes 14 timestamp queries per frame. So the values of a command
//! buffer are resolved together, at its end (`end`), with one resolve call per run of consecutive
//! slots into a scratch buffer, and then copied to their query heap entries by one encoder.
//!
//! ResolveQueryData copies query heap entries to a buffer. When the copy reads entries still
//! waiting here and its destination is in a D3D12 READBACK heap (M4DX_CMD_READBACK_DST from the PE
//! side: only copies write it and only the CPU reads it), the copy is deferred too and runs after
//! the resolves (`defer_copy`). Otherwise (CUSTOM write-back, host and upload heaps, which the GPU
//! may read later in the command buffer) the pending values are resolved right there (`flush`). A
//! later copy or immediate write into the range of a deferred copy flushes first
//! (`deferred_copy_overlaps`), so the two writes keep their order.
//!
//! `M4DX_TS_RESOLVE=now` (or `=0`, or `M4DX_TS_MODE=now`): resolve each timestamp right after writing
//! it, as before. Values are GPU ticks at `MTLDevice.queryTimestampFrequency`, which GetTimestampFrequency
//! reports.
//!
//! `M4DX_TS_MODE=cpu` (default, `cpu` below; `=cb` is #224): no `resolveCounterHeap` on the common path. A
//! timestamp's query heap entry becomes "owed": the counter-heap slot that holds its value, and the
//! command buffer that writes it. A ResolveQueryData into a READBACK heap (only copies write those and
//! only the CPU reads them) copies the entries that aren't owed on the GPU as usual and turns the owed
//! ones into a CPU job: once the command buffer has completed, `MTL4CounterHeap resolveCounterRange:`
//! reads the slots on the CPU and the values are written into the READBACK memory. Jobs run from the
//! commit feedback handler, and before any CPU observation of a fence (FENCE_GET, FENCE_WAIT, which all
//! of ID3D12Fence's paths go through) returns: a fence value the app sees reached comes after the queue
//! timeline value of every command buffer committed before the Signal, so its jobs are written first.
//! Any other reader of an owed entry (ResolveQueryData into GPU-visible memory) first materializes it
//! into the query heap in its own command buffer (`materialize`): from the CPU-resolved value once the
//! writer completed, otherwise with a GPU resolve of the slot (the old cost, rare path). A later GPU write
//! into READBACK bytes a job still has to write takes those bytes from the job (`supersede`), so the later
//! write wins as recorded. The owed map is looked up at encode time, so it relies on lists being applied
//! in queue order: cpu mode is on only with the default `M4DX_ENCODE_ASYNC=queue` and no
//! `M4DX_PARALLEL_ENCODE` (otherwise the per-command-buffer mode, with a log line).
//!
//! With `M4DX_QUEUE_THREADS` > 1 the helper threads encode later chunks of a call while the queue thread
//! still encodes earlier ones. A helper doesn't touch the shared state: it records what its chunk does
//! (`Op`: stamps, ResolveQueryData reads with the owed entries it saw, GPU writes into buffers) in a log of
//! its own (`spec_begin`/`spec_take`), and looks up owed entries in the shared state plus its own earlier
//! stamps. The queue thread applies the log when it commits the chunk, in queue order (`spec_apply`):
//! first it checks that every read sees the same owed entries now that the chunks before it are in, and
//! if one doesn't, the chunk is dropped and encoded again on the queue thread (as a mispredicted start
//! state is). A helper's read that would have to materialize gives the chunk back the same way
//! (DEFERRED). So the jobs, batches and supersedes come out as with one encode thread.
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

use objc2::runtime::ProtocolObject;
use objc2_metal::*;

use crate::device::{Buffer, Device, Mtl};

/// Slots in the ring. A slot is resolved in the command buffer that writes it, so it is free again
/// once that command buffer has run; 4096 timestamps in flight is plenty.
const SLOTS: usize = 4096;
/// Fences ordering a resolve after its writes and the copies after the resolve (reused round-robin).
const FENCES: usize = 256;

pub struct Timestamps {
    pub heap: Mtl<ProtocolObject<dyn MTL4CounterHeap>>,
    /// Resolve target: slot n's value lands at byte 8n.
    scratch: Mtl<ProtocolObject<dyn MTLBuffer>>,
    /// cpu mode: CPU-resolved values on their way to a query heap entry (`materialize`), at byte 8n of
    /// a ring slot n taken for the purpose.
    values: Mtl<ProtocolObject<dyn MTLBuffer>>,
    /// M4DX_TS_INLINE: 4 bytes `settle`'s encoder fills, so it isn't empty (an empty one is dropped).
    pad: Option<Mtl<ProtocolObject<dyn MTLBuffer>>>,
    fences: Vec<Mtl<ProtocolObject<dyn MTLFence>>>,
    next: AtomicUsize,
    next_fence: AtomicUsize,
}
unsafe impl Send for Timestamps {}
unsafe impl Sync for Timestamps {}

/// Work waiting for a command buffer's end: a written timestamp, or a ResolveQueryData copy that
/// reads one. Kept in recording order.
enum Item {
    Stamp { slot: usize, dst: Arc<Buffer>, offset: u64 },
    /// cpu mode: a known value staged at `values[slot]`.
    Value { slot: usize, dst: Arc<Buffer>, offset: u64 },
    Copy { src: Arc<Buffer>, src_offset: u64, dst: Arc<Buffer>, dst_offset: u64, size: u64 },
}

/// Pending work per command buffer (by address). A command buffer is encoded by one thread from
/// begin to end, but different ones are encoded on different threads (queue thread,
/// M4DX_QUEUE_THREADS helpers), hence the lock. A command buffer dropped without `end` (an encode
/// attempt retried later) leaves its entries behind: `begin` clears them when the address is
/// reused, and past PENDING_MAX the oldest go.
struct Pending {
    cb: usize,
    ts: *const Timestamps,
    item: Item,
}
unsafe impl Send for Pending {}
static PENDING: Mutex<Vec<Pending>> = Mutex::new(Vec::new());
const PENDING_MAX: usize = SLOTS / 2;

/// M4DX_TS_RESOLVE=now or =0 (or M4DX_TS_MODE=now): resolve each timestamp right after writing it
/// (the old behaviour).
fn resolve_now() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("M4DX_TS_RESOLVE").is_ok_and(|v| v == "now" || v == "0") || std::env::var("M4DX_TS_MODE").is_ok_and(|v| v == "now")
    })
}

/// cpu mode (the default since 2026-12-07; `M4DX_TS_MODE=cb` gives the per-command-buffer GPU resolve
/// of #224, `=now` the resolve right after each write), with lists encoded in queue order (see the
/// module comment). Measured: M5 Max −10 % GPU busy (hzd4), M4 −18 % Mcycles/frame live, M2 Pro +11 %
/// fps live (research/m3vm4_copyts.md: an MTL4 resolve costs 110–132 µs per call on Apple8).
pub fn cpu_mode() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        let mode = std::env::var("M4DX_TS_MODE").unwrap_or_default();
        let explicit = mode == "cpu";
        if !(explicit || mode.is_empty()) || resolve_now() {
            return false;
        }
        let ordered = crate::encode_pool::mode() == crate::encode_pool::Mode::Queue && !std::env::var("M4DX_PARALLEL_ENCODE").is_ok_and(|v| v == "1");
        if !ordered && explicit {
            eprintln!("m4dx: M4DX_TS_MODE=cpu needs the queue threads (M4DX_ENCODE_ASYNC=queue, no M4DX_PARALLEL_ENCODE); timestamps resolve per command buffer");
        }
        ordered
    })
}

/// `M4DX_TS_INLINE` (on by default, NOTES.md 2026-12-07; `=0` restores the command-buffer-level stamps):
/// EndQuery(TIMESTAMP) is written inside an encoder instead of at command-buffer level. Never with
/// `M4DX_TS_MODE=now` (`resolve_now`).
/// On Apple8 (M2 Pro) a command-buffer-level `writeTimestampIntoHeap` costs ~14 us of GPU time, an
/// encoder-level stamp ~0 (research/m3vm4_copyts.md, research/fix_tsinline.md).
/// - An encoder is open (the list's compute encoder or render pass, or the previous list's render pass
///   carried into this one): the stamp goes at its end (`write_in`), and the encoder ends as without the flag.
///   Except with M4DX_ENC_FOLD, in the ExecuteCommandLists encoder the list took over while it has no work yet:
///   the stamp goes in and it stays open for the list's first work (`write_in_kept`, queue.rs `stamp_inline`).
/// - None is open: the stamp is deferred to the start of the next encoder of application work begun on
///   this thread in the same command buffer (`defer`, `at_encoder_start`, hooked where queue.rs counts
///   encoders).
/// - If the command buffer ends first, or a GPU resolve needs the slot (no work came after the EndQuery
///   then), the stamp goes into a small encoder of its own (`settle`: queue barrier, a 4-byte fill so the
///   encoder isn't empty, stamp). That costs about what the command-buffer stamp does on Apple8, but keeps
///   every stamp encoder-level: mixed with command-buffer-level stamps, encoder-level ones come out of order
///   (a command-buffer stamp read up to ~20 us later than a later encoder's stamp; replay dumps in
///   research/fix_tsinline.md), while encoder-level stamps held by queue barriers never did.
///
/// Semantics. D3D12: the timestamp is taken once all earlier work on the queue has completed.
/// - Command-buffer level: "after work prior to this command in the command buffer is complete"
///   (MTL4CommandBuffer.h); earlier command buffers are ordered by the queue.
/// - Encoder level, compute Precise / render `afterStage:`: "ensures that any prior work finishes" /
///   "only guarantees all draws prior to this command are complete": the work of its own encoder. Measured
///   (bench/tsinlinebench.m), an end-of-encoder stamp comes out before the end of an earlier encoder it isn't
///   ordered after (D3D12 work with no barrier between overlaps), and a start-of-encoder stamp before the
///   end of the earlier work. A queue barrier (after all stages, `MTL4VisibilityOptions::None`) right before
///   the stamp holds it until all earlier work on the queue is done, so every stamp here takes one: the
///   value means what the command-buffer stamp's does. What differs: at the end of an encoder the barrier
///   delays only the stamp; at the start of the next encoder it delays that encoder's work until everything
///   before is done (the first encoder of a list waits so already); and nothing else waits for the stamp,
///   where the command-buffer stamp holds back all later work (on Apple8 that drain is what it costs).
/// Values stay ticks of the same counter, read back the same way (cpu mode or the GPU resolve).
pub fn inline() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| !std::env::var("M4DX_TS_INLINE").is_ok_and(|v| v.trim() == "0") && !resolve_now())
}

/// `M4DX_TS_MERGE` (`auto` since 2026-12-31, `0` turns it off; needs `M4DX_TS_INLINE`; research/timestamp_pass.md): fewer encoder ends and barriers
/// for games that take many timestamps (Satisfactory: two per command list).
/// - `reuse`: a timestamp with no GPU work since the previous one in the same command buffer (one at a list's end, the
///   next at the following list's start) takes the previous one's slot. Both mean "all earlier work is done", and it is
///   the same earlier work.
/// - `pass`: also, a timestamp no longer ends an open render pass. It is held until the pass ends, and all timestamps
///   held in one pass share the stamp written there (`Held`). Where the pass would have ended anyway the value is the same as
///   before. Where the pass now goes on, the value is later: the end of the merged pass. Order stays monotonic and all work
///   before the timestamp is done by then (on a tile-based GPU the draws of a pass finish tile by tile, together),
///   but the time between two timestamps in one pass reads 0 and the first interval gets the whole pass.
/// - `auto` (the default; the others are for measurements): `pass`, and a list that starts with an ExecuteIndirect continues the pass (queue.rs `ei_carry`) only where a timestamp
///   stood between the two lists' draws. A timestamp makes everything after it wait, so a pass cut there costs the store, the
///   load and the overlap of the next pass's vertex work with this one's pixels; one cut at a bare list end keeps the overlap,
///   and joining it can cost more than the store and load (Artisan). M4DX_EI_CARRY is ignored.
///   A held timestamp gets its share of the time from the stamp before the pass to the pass's end, by the draws recorded before it (`Part`), so
///   a pair around some draws of a pass doesn't read 0. Where that isn't possible the timestamp ends the pass (`may_hold`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Merge {
    Off,
    Reuse,
    Pass,
    Auto,
}

fn parse_merge(v: &str) -> Merge {
    match v.trim() {
        "reuse" => Merge::Reuse,
        "pass" => Merge::Pass,
        "0" => Merge::Off,
        _ => Merge::Auto,
    }
}

/// `Pass` and `Auto` only with the sync switches it needs (queue.rs `joining_is_safe`), otherwise `Off`.
pub fn merge() -> Merge {
    static V: std::sync::OnceLock<Merge> = std::sync::OnceLock::new();
    if crate::queue::joined_test() {
        return if crate::queue::joined_auto() { Merge::Auto } else { Merge::Pass };
    }
    let want = *V.get_or_init(|| if inline() { std::env::var("M4DX_TS_MERGE").map_or(Merge::Auto, |v| parse_merge(&v)) } else { Merge::Off });
    if matches!(want, Merge::Pass | Merge::Auto) && !crate::queue::joining_is_safe() { Merge::Off } else { want }
}

thread_local! {
    /// M4DX_TS_MERGE: (command buffer, slot) of the last stamp on this thread, while no GPU work was encoded after it.
    static LAST: std::cell::Cell<Option<(usize, usize)>> = const { std::cell::Cell::new(None) };
    /// The same, whatever was encoded after it.
    static PREV: std::cell::Cell<Option<(usize, usize)>> = const { std::cell::Cell::new(None) };
}

/// A stamp's own write was encoded: `LAST` and `PREV`.
fn stamped(cb: usize, slot: usize) {
    LAST.with(|l| l.set(Some((cb, slot))));
    PREV.with(|l| l.set(Some((cb, slot))));
}

/// The GPU read a held timestamp's entry before the CPU had its value: such a reader gets the pass's end for all of them.
static GPU_READER: AtomicBool = AtomicBool::new(false);

/// Whether a timestamp may leave the open render pass of `cb` going. `Auto`: only if it can get a value of its own, which takes an earlier stamp in the
/// command buffer and a CPU that works the value out (`Part`).
pub fn may_hold(m: Merge, cb: &ProtocolObject<dyn MTL4CommandBuffer>) -> bool {
    match m {
        Merge::Pass => true,
        Merge::Auto => cpu_mode() && !GPU_READER.load(Ordering::Relaxed) && PREV.with(|l| l.get()).is_some_and(|l| l.0 == key(cb)),
        _ => false,
    }
}

/// Where in a render pass a timestamp was held: after `at` of its draws. `from`: the slot of the last stamp before the pass.
#[derive(Clone)]
struct Part {
    from: usize,
    at: u32,
    /// The pass's draws, set when it ends.
    total: Arc<AtomicU32>,
}

/// The value after `at` of `total` draws of a pass that ended at `end`, the stamp before it being `from`: every draw counts the same. Never before
/// `from` nor after `end`, and later for more draws, so timestamps stay in order.
fn split(from: u64, end: u64, at: u32, total: u32) -> u64 {
    if from == 0 || from >= end || at >= total {
        return end;
    }
    from + ((end - from) as u128 * at as u128 / total as u128) as u64
}

#[cfg(test)]
thread_local! {
    /// Timestamps that shared the previous slot, on this thread.
    pub(crate) static REUSES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// GPU work other than a stamp's own is about to be encoded on this thread (queue.rs: every encoder it opens, and work that continues an open compute encoder).
pub fn work() {
    LAST.with(|l| l.set(None));
}

/// The slot a timestamp in command buffer `cb` can share: no work since that stamp.
fn last_slot(cb: usize) -> Option<usize> {
    LAST.with(|l| l.get()).filter(|l| l.0 == cb).map(|l| l.1)
}

/// `M4DX_TS_MERGE=pass`: the slot of the timestamps held in an open render pass, written when the pass ends.
pub struct Held {
    cb: usize,
    slot: usize,
    ts: *const Timestamps,
    /// `Part::from` and `Part::total`.
    from: Option<usize>,
    total: Arc<AtomicU32>,
}

impl Held {
    /// Writes the stamp at the end of the pass, which has `draws` draws (the caller ends `enc` right after).
    pub fn write(self, enc: &ProtocolObject<dyn MTL4RenderCommandEncoder>, draws: u32) {
        self.total.store(draws, Ordering::Relaxed);
        unsafe { &*self.ts }.stamp_in(self.cb, InlineEnc::Render(enc), self.slot);
    }
}

/// An open encoder for `Timestamps::write_in`.
pub enum InlineEnc<'a> {
    Compute(&'a ProtocolObject<dyn MTL4ComputeCommandEncoder>),
    Render(&'a ProtocolObject<dyn MTL4RenderCommandEncoder>),
}

/// Stages a queue barrier before an encoder-level stamp waits for (all of them) and holds.
fn hold_stages(render: bool) -> MTLStages {
    if render { MTLStages::Vertex | MTLStages::Fragment | MTLStages::Object | MTLStages::Mesh | MTLStages::Tile } else { MTLStages::Dispatch | MTLStages::Blit }
}

/// Metal writes at most 4 encoder-level timestamps per encoder; later ones stay unwritten (M5 Max and M2 Pro,
/// research/fix_tsinline.md). The next encoder takes the deferred stamps and may get one more at its end
/// (`write_in`), so at most 3 wait: a 4th first sends them to an encoder of their own (`settle`).
const MAX_DEFER: usize = 3;

/// A stamp deferred to the next encoder: (command buffer, slot, counter heap owner).
struct Deferred {
    cb: usize,
    slot: usize,
    ts: *const Timestamps,
}

thread_local! {
    static DEFER: RefCell<Vec<Deferred>> = const { RefCell::new(Vec::new()) };
}

/// A new encoder of application work on this thread (queue.rs `note_encoder`, before the encoder's own
/// barriers): the stamps deferred by `Timestamps::defer` go at its start, behind a queue barrier.
pub fn at_encoder_start(enc: &ProtocolObject<dyn MTL4CommandEncoder>) {
    if !inline() {
        return;
    }
    let d = DEFER.with(|d| std::mem::take(&mut *d.borrow_mut()));
    if d.is_empty() {
        return;
    }
    use objc2::runtime::NSObjectProtocol;
    let render = enc.respondsToSelector(objc2::sel!(writeTimestampWithGranularity:afterStage:intoHeap:atIndex:));
    if !render && !enc.respondsToSelector(objc2::sel!(writeTimestampWithGranularity:intoHeap:atIndex:)) {
        // Not expected (app work is in compute and render encoders): left for `settle`.
        DEFER.with(|v| *v.borrow_mut() = d);
        return;
    }
    crate::stats::barrier_kind("ts_next", MTLStages::All.bits() as u64, hold_stages(render).bits() as u64);
    enc.barrierAfterQueueStages_beforeStages_visibilityOptions(MTLStages::All, hold_stages(render), MTL4VisibilityOptions::None);
    for x in &d {
        let heap = unsafe { &(*x.ts).heap };
        // The type checked above: the protocol object is the same Objective-C object.
        if render {
            let r = unsafe { &*(enc as *const ProtocolObject<dyn MTL4CommandEncoder> as *const ProtocolObject<dyn MTL4RenderCommandEncoder>) };
            unsafe { r.writeTimestampWithGranularity_afterStage_intoHeap_atIndex(MTL4TimestampGranularity::Precise, MTLRenderStages::Vertex, heap, x.slot) };
        } else {
            let c = unsafe { &*(enc as *const ProtocolObject<dyn MTL4CommandEncoder> as *const ProtocolObject<dyn MTL4ComputeCommandEncoder>) };
            unsafe { c.writeTimestampWithGranularity_intoHeap_atIndex(MTL4TimestampGranularity::Precise, heap, x.slot) };
        }
    }
    crate::passlog::ev(|| format!("J n {}", d.len()));
    crate::stats::count(crate::stats::TS_NEXT, d.len() as u64);
}

/// Writes `cb`'s deferred stamps now, in an encoder of their own (no encoder may be open on `cb`): before
/// `cb` ends and before a GPU resolve. Ones of another command buffer were left by an encode attempt that
/// was dropped: they go.
fn settle(cb: &ProtocolObject<dyn MTL4CommandBuffer>) {
    if !inline() {
        return;
    }
    let k = key(cb);
    let d: Vec<Deferred> = DEFER.with(|d| std::mem::take(&mut *d.borrow_mut())).into_iter().filter(|x| x.cb == k).collect();
    let Some(first) = d.first() else { return };
    let ts = unsafe { &*first.ts };
    let enc = match (cb.computeCommandEncoder(), ts.pad.as_ref()) {
        (Some(enc), Some(pad)) => {
            crate::stats::barrier_kind("ts_tail", MTLStages::All.bits() as u64, hold_stages(false).bits() as u64);
            enc.barrierAfterQueueStages_beforeStages_visibilityOptions(MTLStages::All, hold_stages(false), MTL4VisibilityOptions::None);
            unsafe { enc.fillBuffer_range_value(pad, objc2_foundation::NSRange { location: 0, length: 4 }, 0) };
            Some(enc)
        }
        (enc, _) => {
            if let Some(e) = enc {
                e.endEncoding();
            }
            None
        }
    };
    for x in &d {
        let heap = unsafe { &(*x.ts).heap };
        match &enc {
            Some(e) => unsafe { e.writeTimestampWithGranularity_intoHeap_atIndex(MTL4TimestampGranularity::Precise, heap, x.slot) },
            None => unsafe { cb.writeTimestampIntoHeap_atIndex(heap, x.slot) },
        }
    }
    if let Some(e) = enc {
        e.endEncoding();
    }
    crate::passlog::ev(|| format!("J e {}", d.len()));
    crate::stats::count(crate::stats::TS_TAIL, d.len() as u64);
}

fn key(cb: &ProtocolObject<dyn MTL4CommandBuffer>) -> usize {
    cb as *const _ as *const u8 as usize
}

fn pending_lock() -> std::sync::MutexGuard<'static, Vec<Pending>> {
    PENDING.lock().unwrap_or_else(|e| e.into_inner())
}

fn push(p: Pending) {
    let mut v = pending_lock();
    if v.len() >= PENDING_MAX {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| eprintln!("m4dx: too many unresolved timestamps; dropping the oldest"));
        v.remove(0);
    }
    v.push(p);
}

/// A new command buffer: entries left at its address by a dropped one are stale.
pub fn begin(cb: &ProtocolObject<dyn MTL4CommandBuffer>) {
    let k = key(cb);
    if inline() {
        // Left by a command buffer dropped before its end on this thread.
        DEFER.with(|d| d.borrow_mut().clear());
        work();
        PREV.with(|l| l.set(None));
    }
    if cpu_mode() && OPEN.load(Ordering::Relaxed) != 0 {
        cpu_forget(k);
    }
    let mut v = pending_lock();
    if v.iter().any(|p| p.cb == k) {
        v.retain(|p| p.cb != k);
    }
}

/// Whether `cb` has timestamps waiting to be resolved.
pub fn pending(cb: &ProtocolObject<dyn MTL4CommandBuffer>) -> bool {
    let k = key(cb);
    pending_lock().iter().any(|p| p.cb == k)
}

/// ResolveQueryData: when `cb` has timestamps waiting and the destination is CPU-visible, records
/// the copy to run after them at the command buffer's end and returns true. False: the caller
/// copies now (after `flush` if `pending`).
pub fn defer_copy(cb: &ProtocolObject<dyn MTL4CommandBuffer>, src: &Arc<Buffer>, src_offset: u64, dst: &Arc<Buffer>, dst_offset: u64, size: u64) -> bool {
    if resolve_now() {
        return false;
    }
    let k = key(cb);
    let ts = {
        let v = pending_lock();
        let Some(p) = v.iter().find(|p| p.cb == k) else { return false };
        p.ts
    };
    push(Pending { cb: k, ts, item: Item::Copy { src: src.clone(), src_offset, dst: dst.clone(), dst_offset, size } });
    crate::stats::count(crate::stats::TS_DEFERRED_COPIES, 1);
    true
}

/// Whether GPU work about to write bytes [va, va + len) in `cb` would overlap the destination of a
/// ResolveQueryData copy deferred to `cb`'s end. The caller then flushes first, so the writes keep
/// their recorded order (the later write wins, as in D3D12).
pub fn deferred_copy_overlaps(cb: &ProtocolObject<dyn MTL4CommandBuffer>, va: u64, len: u64) -> bool {
    let k = key(cb);
    pending_lock().iter().any(|p| {
        p.cb == k
            && matches!(&p.item, Item::Copy { dst, dst_offset, size, .. }
                if va < dst.gpu_va + dst_offset + size && dst.gpu_va + dst_offset < va.saturating_add(len))
    })
}

/// Resolves `cb`'s pending timestamps (and runs its deferred copies) now. No encoder may be open on
/// `cb`. Later readers of the destinations have to wait on the blit stage.
pub fn flush(cb: &ProtocolObject<dyn MTL4CommandBuffer>) -> Result<(), &'static str> {
    settle(cb);
    let k = key(cb);
    let mine: Vec<Pending> = {
        let mut v = pending_lock();
        if !v.iter().any(|p| p.cb == k) {
            return Ok(());
        }
        let (mine, rest) = std::mem::take(&mut *v).into_iter().partition(|p| p.cb == k);
        *v = rest;
        mine
    };
    // One device per process in practice; group by Timestamps all the same.
    let mut i = 0;
    while i < mine.len() {
        let ts = unsafe { &*mine[i].ts };
        let j = mine[i..].iter().position(|p| p.ts != mine[i].ts).map_or(mine.len(), |n| i + n);
        ts.run(cb, mine[i..j].iter().map(|p| &p.item))?;
        i = j;
    }
    Ok(())
}

/// `flush`, then ends `cb`. Every command buffer that may hold a timestamp ends through this.
pub fn end(cb: &ProtocolObject<dyn MTL4CommandBuffer>) {
    if let Err(e) = flush(cb) {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| eprintln!("m4dx: timestamp resolve failed ({e}): those queries read stale values"));
    }
    cb.endCommandBuffer();
}

impl Timestamps {
    pub fn new(device: &Device) -> Result<Timestamps, String> {
        let d = MTL4CounterHeapDescriptor::new();
        d.setType(MTL4CounterHeapType::Timestamp);
        unsafe { d.setCount(SLOTS) };
        let heap = device.mtl.newCounterHeapWithDescriptor_error(&d).map_err(|e| format!("timestamp heap: {e:?}"))?;
        let entry = device.mtl.sizeOfCounterHeapEntry(MTL4CounterHeapType::Timestamp);
        if entry != 8 {
            return Err(format!("timestamp heap entries are {entry} bytes, not 8"));
        }
        let scratch = device.mtl.newBufferWithLength_options(SLOTS * 8, MTLResourceOptions::StorageModePrivate).ok_or("timestamp scratch")?;
        device.add_resident(ProtocolObject::from_ref(&*scratch));
        let values = device.mtl.newBufferWithLength_options(SLOTS * 8, MTLResourceOptions::StorageModeShared).ok_or("timestamp values")?;
        device.add_resident(ProtocolObject::from_ref(&*values));
        let pad = if inline() {
            let b = device.mtl.newBufferWithLength_options(16, MTLResourceOptions::StorageModePrivate).ok_or("timestamp pad")?;
            device.add_resident(ProtocolObject::from_ref(&*b));
            Some(Mtl(b))
        } else {
            None
        };
        let fences = (0..FENCES).map(|_| device.mtl.newFence().map(Mtl)).collect::<Option<Vec<_>>>().ok_or("fences")?;
        Ok(Timestamps { heap: Mtl(heap), scratch: Mtl(scratch), values: Mtl(values), pad, fences, next: AtomicUsize::new(0), next_fence: AtomicUsize::new(0) })
    }

    fn fence(&self) -> &ProtocolObject<dyn MTLFence> {
        &self.fences[self.next_fence.fetch_add(1, Ordering::Relaxed) % FENCES]
    }

    /// Writes a GPU timestamp into `cb` once all earlier work in it is done; its 8 bytes reach the
    /// query heap entry when `cb` ends or is flushed (`flush`, `end`). No encoder may be open on
    /// `cb`. Returns whether it was resolved already (M4DX_TS_RESOLVE=now): then later readers of
    /// the entry have to wait on the blit stage.
    pub fn write(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, dst: &Arc<Buffer>, offset: u64) -> Result<bool, &'static str> {
        settle(cb);
        let slot = self.next.fetch_add(1, Ordering::Relaxed) % SLOTS;
        unsafe { cb.writeTimestampIntoHeap_atIndex(&self.heap, slot) };
        self.wrote(cb, slot, dst, offset)
    }

    /// M4DX_TS_INLINE: writes the timestamp inside `enc`, an encoder open on `cb`, after the work encoded
    /// in it so far and behind a queue barrier (see `inline`); the caller ends `enc` right after. The
    /// value reaches the query heap entry as `write`'s does. Never with M4DX_TS_RESOLVE=now.
    pub fn write_in(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, enc: InlineEnc<'_>, dst: &Arc<Buffer>, offset: u64) -> Result<(), &'static str> {
        let slot = self.next.fetch_add(1, Ordering::Relaxed) % SLOTS;
        self.stamp_in(key(cb), enc, slot);
        self.wrote(cb, slot, dst, offset).map(|_| ())
    }

    /// The queue barrier and the stamp of `write_in`, into `slot`.
    fn stamp_in(&self, cb: usize, enc: InlineEnc<'_>, slot: usize) {
        let (e, render): (&ProtocolObject<dyn MTL4CommandEncoder>, bool) = match enc {
            InlineEnc::Compute(e) => (ProtocolObject::from_ref(e), false),
            InlineEnc::Render(e) => (ProtocolObject::from_ref(e), true),
        };
        crate::stats::barrier_kind("ts_inline", MTLStages::All.bits() as u64, hold_stages(render).bits() as u64);
        e.barrierAfterQueueStages_beforeStages_visibilityOptions(MTLStages::All, hold_stages(render), MTL4VisibilityOptions::None);
        match enc {
            InlineEnc::Compute(e) => unsafe { e.writeTimestampWithGranularity_intoHeap_atIndex(MTL4TimestampGranularity::Precise, &self.heap, slot) },
            InlineEnc::Render(e) => unsafe { e.writeTimestampWithGranularity_afterStage_intoHeap_atIndex(MTL4TimestampGranularity::Precise, MTLRenderStages::Fragment, &self.heap, slot) },
        }
        crate::stats::count(crate::stats::TS_INLINE, 1);
        stamped(cb, slot);
    }

    /// M4DX_TS_MERGE: no GPU work was encoded in `cb` since the last stamp: the entry gets that stamp's value. False: there
    /// was some (or no stamp yet), nothing done.
    pub fn reuse(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, dst: &Arc<Buffer>, offset: u64) -> Result<bool, &'static str> {
        let Some(slot) = last_slot(key(cb)) else { return Ok(false) };
        crate::stats::count(crate::stats::TS_REUSED, 1);
        #[cfg(test)]
        REUSES.set(REUSES.get() + 1);
        self.wrote(cb, slot, dst, offset).map(|_| true)
    }

    /// M4DX_TS_MERGE=pass or auto: a timestamp while a render pass is open, after `at` of its draws; the pass goes on. `held`: the pass's, if it has one
    /// already.
    pub fn hold(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, held: &mut Option<Held>, at: u32, dst: &Arc<Buffer>, offset: u64) -> Result<(), &'static str> {
        let h = held.get_or_insert_with(|| Held {
            cb: key(cb),
            slot: self.next.fetch_add(1, Ordering::Relaxed) % SLOTS,
            ts: self,
            // Nothing is stamped while a pass is open: this is the last one before it.
            from: if merge() == Merge::Auto { PREV.with(|l| l.get()).filter(|l| l.0 == key(cb)).map(|l| l.1) } else { None },
            total: Arc::new(AtomicU32::new(0)),
        });
        crate::stats::count(crate::stats::TS_HELD, 1);
        let part = h.from.map(|from| Part { from, at, total: h.total.clone() });
        self.wrote_part(cb, h.slot, part, dst, offset).map(|_| ())
    }

    /// `write_in` into an encoder that stays open with no work in it yet (M4DX_ENC_FOLD's ExecuteCommandLists
    /// encoder): a 4-byte fill first, so the encoder isn't dropped as empty (its stamps would never be written)
    /// if no work follows. Later work in it runs after the stamp, as in the next encoder (case 2 of `inline`).
    pub fn write_in_kept(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, enc: InlineEnc<'_>, dst: &Arc<Buffer>, offset: u64) -> Result<(), &'static str> {
        if let (InlineEnc::Compute(e), Some(pad)) = (&enc, self.pad.as_ref()) {
            unsafe { e.fillBuffer_range_value(pad, objc2_foundation::NSRange { location: 0, length: 4 }, 0) };
        }
        crate::stats::count(crate::stats::TS_KEPT, 1);
        self.write_in(cb, enc, dst, offset)
    }

    /// M4DX_TS_INLINE with no encoder open on `cb`: the stamp goes at the start of the next encoder begun
    /// on this thread (`at_encoder_start`), or into an encoder of its own if none comes first (`settle`).
    pub fn defer(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, dst: &Arc<Buffer>, offset: u64) -> Result<(), &'static str> {
        if DEFER.with(|d| d.borrow().len()) >= MAX_DEFER {
            settle(cb);
        }
        let slot = self.next.fetch_add(1, Ordering::Relaxed) % SLOTS;
        DEFER.with(|d| d.borrow_mut().push(Deferred { cb: key(cb), slot, ts: self }));
        stamped(key(cb), slot);
        self.wrote(cb, slot, dst, offset).map(|_| ())
    }

    /// The bookkeeping of a timestamp just written into `slot` in `cb` for the entry at `dst` + `offset`.
    fn wrote(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, slot: usize, dst: &Arc<Buffer>, offset: u64) -> Result<bool, &'static str> {
        self.wrote_part(cb, slot, None, dst, offset)
    }

    fn wrote_part(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, slot: usize, part: Option<Part>, dst: &Arc<Buffer>, offset: u64) -> Result<bool, &'static str> {
        crate::calls::n(crate::calls::K::TimestampWrite, 1);
        if cpu_mode() {
            let op = Op::Stamp { cb: key(cb), dst: dst.clone(), offset, at: Slot { slot, ts: self, part } };
            if let Some(Op::Stamp { cb, dst, offset, at }) = spec_push(op) {
                let mut c = cpu_lock();
                c.stamp(cb, &dst, offset, at);
                c.update_live();
            }
            return Ok(false);
        }
        let item = Item::Stamp { slot, dst: dst.clone(), offset };
        if resolve_now() {
            self.run(cb, std::iter::once(&item))?;
            return Ok(true);
        }
        push(Pending { cb: key(cb), ts: self, item });
        Ok(false)
    }

    /// In `cb` at its current position: resolves the timestamps of `items` into the scratch buffer
    /// (one call per run of consecutive slots), then, in one encoder and in order, copies them to
    /// their query heap entries and runs the deferred copies.
    fn run<'a>(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, items: impl Iterator<Item = &'a Item>) -> Result<(), &'static str> {
        settle(cb);
        let items: Vec<&Item> = items.collect();
        let mut slots: Vec<usize> = items.iter().filter_map(|i| if let Item::Stamp { slot, .. } = i { Some(*slot) } else { None }).collect();
        slots.sort_unstable();
        slots.dedup();
        let mut runs: Vec<(usize, usize)> = Vec::new();
        for s in slots {
            match runs.last_mut() {
                Some((a, n)) if *a + *n == s => *n += 1,
                _ => runs.push((s, 1)),
            }
        }
        let (written, resolved) = (self.fence(), self.fence());
        if !runs.is_empty() {
            // The resolves have to see the writes: an encoder that waits for all earlier work on
            // the queue and then updates the fence the resolves wait for.
            crate::stats::enc_open(cb as *const _ as *const u8 as usize, "ts_resolve");
            let enc = cb.computeCommandEncoder().ok_or("no compute encoder")?;
            enc.barrierAfterQueueStages_beforeStages_visibilityOptions(MTLStages::All, MTLStages::Dispatch, MTL4VisibilityOptions::Device);
            enc.updateFence_afterEncoderStages(written, MTLStages::Dispatch);
            enc.endEncoding();
            let base = self.scratch.gpuAddress();
            let last = runs.len() - 1;
            crate::stats::count(crate::stats::TS_RESOLVES, runs.len() as u64);
            for (i, (slot, n)) in runs.iter().enumerate() {
                unsafe {
                    cb.resolveCounterHeap_withRange_intoBuffer_waitFence_updateFence(
                        &self.heap,
                        objc2_foundation::NSRange { location: *slot, length: *n },
                        MTL4BufferRange { bufferAddress: base + 8 * *slot as u64, length: 8 * *n as u64 },
                        Some(written),
                        if i == last { Some(resolved) } else { None },
                    )
                };
            }
        }
        crate::stats::enc_open(cb as *const _ as *const u8 as usize, "ts_copy");
        let enc = cb.computeCommandEncoder().ok_or("no compute encoder")?;
        if runs.is_empty() {
            enc.barrierAfterQueueStages_beforeStages_visibilityOptions(MTLStages::All, MTLStages::Blit, MTL4VisibilityOptions::Device);
        } else {
            enc.waitForFence_beforeEncoderStages(resolved, MTLStages::Blit);
        }
        // Copies inside one encoder aren't ordered: a deferred ResolveQueryData copy waits for the
        // query heap entries copied before it.
        let mut unordered = false;
        for it in &items {
            match it {
                Item::Stamp { slot, dst, offset } => {
                    unsafe { enc.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(&self.scratch, 8 * *slot, &dst.mtl, *offset as _, 8) };
                    unordered = true;
                }
                Item::Value { slot, dst, offset } => {
                    unsafe { enc.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(&self.values, 8 * *slot, &dst.mtl, *offset as _, 8) };
                    unordered = true;
                }
                Item::Copy { src, src_offset, dst, dst_offset, size } => {
                    if unordered {
                        enc.barrierAfterEncoderStages_beforeEncoderStages_visibilityOptions(MTLStages::Blit, MTLStages::Blit, MTL4VisibilityOptions::Device);
                        unordered = false;
                    }
                    unsafe { enc.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(&src.mtl, *src_offset as _, &dst.mtl, *dst_offset as _, *size as _) };
                }
            }
        }
        enc.endEncoding();
        Ok(())
    }
}

// ---- M4DX_TS_MODE=cpu ----------------------------------------------------------------------------

/// A queue timeline event and the value it reaches after a commit.
type TimelineAt = (Mtl<ProtocolObject<dyn MTLSharedEvent>>, u64);

/// The command buffer a timestamp or a CPU job belongs to: complete once its commit's feedback
/// handler ran or the queue timeline reached its value.
struct Batch {
    done: AtomicBool,
    at: Mutex<Option<TimelineAt>>,
}

impl Batch {
    fn reached(&self) -> bool {
        self.done.load(Ordering::Acquire) || self.at.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|(ev, v)| ev.signaledValue() >= *v)
    }
}

/// Where a timestamp's value is found once its command buffer completed.
#[derive(Clone)]
struct Slot {
    slot: usize,
    ts: *const Timestamps,
    part: Option<Part>,
}

impl Slot {
    fn read(&self) -> u64 {
        let v = resolve_slot(self.ts, self.slot);
        match &self.part {
            Some(p) => split(resolve_slot(self.ts, p.from), v, p.at, p.total.load(Ordering::Relaxed)),
            None => v,
        }
    }
}

/// A query heap entry whose latest timestamp is only in the counter heap (cpu mode).
struct Owed {
    at: Slot,
    batch: Arc<Batch>,
    /// Read on the CPU once `batch` completed (the slot may be reused after that).
    value: Option<u64>,
}

enum Src {
    Slot(Slot),
    Value(u64),
}

/// 8 bytes of a READBACK buffer the CPU writes once `Job::batch` completed; `mask`: which bytes are
/// still ours (a later GPU write takes the others).
struct JobWrite {
    dst: Arc<Buffer>,
    off: u64,
    src: Src,
    mask: u8,
}

struct Job {
    batch: Arc<Batch>,
    writes: Vec<JobWrite>,
}

#[derive(Default)]
struct CpuState {
    /// Batches of command buffers not yet committed, by command buffer address.
    open: Vec<(usize, Arc<Batch>)>,
    /// Owed entries per query heap buffer (by address; the Weak tells a reused address apart).
    owed: HashMap<usize, (Weak<Buffer>, BTreeMap<u64, Owed>)>,
    /// Jobs in recording order.
    jobs: Vec<Job>,
    /// Owed entries without a value yet.
    unresolved: usize,
    /// (query heap address, offset) of the entries stamped without a value yet, in stamp order, so
    /// `drain` doesn't walk every owed entry (Satisfactory: thousands, on every fence read). An item can
    /// be stale (the entry got a later stamp, a value, or was removed): `drain` skips those.
    pend: Vec<(usize, u64, Arc<Batch>)>,
}
unsafe impl Send for CpuState {}

static CPU: Mutex<Option<CpuState>> = Mutex::new(None);
/// Jobs + unresolved owed entries: `drain` has nothing to do at 0.
static LIVE: AtomicUsize = AtomicUsize::new(0);
/// Open batches: `committed` has nothing to do at 0.
static OPEN: AtomicUsize = AtomicUsize::new(0);

struct CpuGuard(std::sync::MutexGuard<'static, Option<CpuState>>);
impl std::ops::Deref for CpuGuard {
    type Target = CpuState;
    fn deref(&self) -> &CpuState {
        self.0.as_ref().unwrap()
    }
}
impl std::ops::DerefMut for CpuGuard {
    fn deref_mut(&mut self) -> &mut CpuState {
        self.0.as_mut().unwrap()
    }
}

fn cpu_lock() -> CpuGuard {
    let mut g = CPU.lock().unwrap_or_else(|e| e.into_inner());
    if g.is_none() {
        *g = Some(CpuState::default());
    }
    CpuGuard(g)
}

impl CpuState {
    fn batch_of(&mut self, cb: usize) -> Arc<Batch> {
        if let Some((_, b)) = self.open.iter().find(|(k, _)| *k == cb) {
            return b.clone();
        }
        let b = Arc::new(Batch { done: AtomicBool::new(false), at: Mutex::new(None) });
        self.open.push((cb, b.clone()));
        OPEN.store(self.open.len(), Ordering::Relaxed);
        b
    }

    /// A timestamp written into `slot` in command buffer `cb` for the query heap entry at `dst` + `offset`.
    fn stamp(&mut self, cb: usize, dst: &Arc<Buffer>, offset: u64, at: Slot) {
        let batch = self.batch_of(cb);
        let e = self.owed.entry(Arc::as_ptr(dst) as usize).or_insert_with(|| (Arc::downgrade(dst), BTreeMap::new()));
        if !e.0.ptr_eq(&Arc::downgrade(dst)) {
            *e = (Arc::downgrade(dst), BTreeMap::new());
        }
        let prev = e.1.insert(offset, Owed { at, batch: batch.clone(), value: None });
        if prev.is_none_or(|p| p.value.is_some()) {
            self.unresolved += 1;
        }
        self.pend.push((Arc::as_ptr(dst) as usize, offset, batch));
    }

    /// The offsets of the owed entries of `src` that [src_offset, src_offset + size) touches, sorted;
    /// with `local`'s (query heap address, offset) stamps counted as owed too.
    fn hits(&self, local: &[(usize, u64)], src: &Arc<Buffer>, src_offset: u64, size: u64) -> Vec<u64> {
        let k = Arc::as_ptr(src) as usize;
        let end = src_offset.saturating_add(size);
        let lo = src_offset.saturating_sub(7);
        let mut hits: Vec<u64> = match self.owed.get(&k) {
            Some((w, m)) if w.ptr_eq(&Arc::downgrade(src)) => m.range(lo..end).map(|(o, _)| *o).filter(|o| o + 8 > src_offset).collect(),
            _ => Vec::new(),
        };
        let before = hits.len();
        hits.extend(local.iter().filter(|(b, o)| *b == k && *o >= lo && *o < end && o + 8 > src_offset).map(|(_, o)| *o));
        if hits.len() != before {
            hits.sort_unstable();
            hits.dedup();
        }
        hits
    }

    /// A ResolveQueryData into READBACK memory in command buffer `cb` whose owed entries are `hits`
    /// (non-empty, inside the source range): a CPU job writes them once `cb` completed.
    fn job(&mut self, cb: usize, src: &Arc<Buffer>, src_offset: u64, dst: &Arc<Buffer>, dst_offset: u64, size: u64, hits: &[u64]) {
        let batch = self.batch_of(cb);
        let m = &self.owed[&(Arc::as_ptr(src) as usize)].1;
        let writes = hits
            .iter()
            .map(|o| {
                let e = &m[o];
                let src = match e.value {
                    Some(v) => Src::Value(v),
                    None => Src::Slot(e.at.clone()),
                };
                JobWrite { dst: dst.clone(), off: dst_offset + (o - src_offset), src, mask: 0xff }
            })
            .collect();
        // This copy writes the whole destination range after the jobs recorded so far.
        self.supersede(dst.gpu_va + dst_offset, size);
        self.jobs.push(Job { batch, writes });
        crate::stats::count(crate::stats::TS_DEFERRED_COPIES, 1);
    }

    fn update_live(&self) {
        LIVE.store(self.jobs.len() + self.unresolved, Ordering::Release);
    }

    fn recount(&mut self) {
        self.unresolved = self.owed.values().flat_map(|(_, m)| m.values()).filter(|o| o.value.is_none()).count();
        self.update_live();
    }

    /// Takes the bytes [va, va + len) away from every job not run yet.
    fn supersede(&mut self, va: u64, len: u64) {
        for j in &mut self.jobs {
            for w in &mut j.writes {
                let a = w.dst.gpu_va + w.off;
                if va < a + 8 && a < va.saturating_add(len) {
                    for b in 0..8u64 {
                        if (a + b) >= va && (a + b) < va + len {
                            w.mask &= !(1u8 << b);
                        }
                    }
                }
            }
        }
    }
}

fn resolve_slot(ts: *const Timestamps, slot: usize) -> u64 {
    let ts = unsafe { &*ts };
    let d = unsafe { ts.heap.resolveCounterRange(objc2_foundation::NSRange { location: slot, length: 1 }) };
    match d {
        Some(d) if d.len() >= 8 => {
            let v = d.to_vec();
            u64::from_le_bytes(v[..8].try_into().unwrap())
        }
        _ => 0,
    }
}

/// A command buffer dropped without being committed (an encode retried later): its timestamps and
/// jobs will never complete.
fn cpu_forget(cb: usize) {
    let mut c = cpu_lock();
    let Some(i) = c.open.iter().position(|(k, _)| *k == cb) else { return };
    let (_, b) = c.open.swap_remove(i);
    OPEN.store(c.open.len(), Ordering::Relaxed);
    c.jobs.retain(|j| !Arc::ptr_eq(&j.batch, &b));
    for (_, m) in c.owed.values_mut() {
        m.retain(|_, o| !Arc::ptr_eq(&o.batch, &b));
    }
    c.recount();
}

/// Batches handed to the commit feedback handler (`completed`).
pub struct Committed(Vec<Arc<Batch>>);

/// `cbs` were just committed on a queue whose timeline reaches `value` after them.
pub fn committed(cbs: &[&ProtocolObject<dyn MTL4CommandBuffer>], timeline: &ProtocolObject<dyn MTLSharedEvent>, value: u64) -> Option<Committed> {
    if OPEN.load(Ordering::Relaxed) == 0 {
        return None;
    }
    let mut c = cpu_lock();
    let mut out = Vec::new();
    for cb in cbs {
        let k = key(cb);
        if let Some(i) = c.open.iter().position(|(o, _)| *o == k) {
            let (_, b) = c.open.swap_remove(i);
            *b.at.lock().unwrap_or_else(|e| e.into_inner()) = Some((Mtl(objc2::Message::retain(timeline)), value));
            out.push(b);
        }
    }
    OPEN.store(c.open.len(), Ordering::Relaxed);
    (!out.is_empty()).then_some(Committed(out))
}

/// From the commit feedback handler: the batches' GPU work is done.
pub fn completed(c: &Committed) {
    for b in &c.0 {
        b.done.store(true, Ordering::Release);
    }
    drain();
}

/// Reads the values of completed timestamps and runs the completed jobs. Called from the commit
/// feedback handler and after every CPU fence observation, before it returns.
pub fn drain() {
    if LIVE.load(Ordering::Acquire) == 0 {
        return;
    }
    objc2::rc::autoreleasepool(|_| {
        let mut c = cpu_lock();
        if c.unresolved != 0 {
            let mut n = 0;
            let mut pend = std::mem::take(&mut c.pend);
            pend.retain(|(k, off, b)| {
                // Batches complete in commit order per queue, but not across queues: check each.
                let Some((_, m)) = c.owed.get_mut(k) else { return false };
                let Some(o) = m.get_mut(off) else { return false };
                if o.value.is_some() || !Arc::ptr_eq(&o.batch, b) {
                    return false;
                }
                if !b.reached() {
                    return true;
                }
                o.value = Some(o.at.read());
                n += 1;
                false
            });
            c.unresolved -= n;
            // Items of a dropped command buffer's batch never complete: forget them once they pile up.
            if pend.len() > 2 * c.unresolved + 1024 {
                let owed = &c.owed;
                pend.retain(|(k, off, b)| owed.get(k).and_then(|(_, m)| m.get(off)).is_some_and(|o| o.value.is_none() && Arc::ptr_eq(&o.batch, b)));
            }
            c.pend = pend;
        } else {
            c.pend.clear();
        }
        if !c.jobs.is_empty() {
            let jobs = std::mem::take(&mut c.jobs);
            let mut rest = Vec::new();
            let mut ran = 0u64;
            for j in jobs {
                if !j.batch.reached() {
                    rest.push(j);
                    continue;
                }
                for w in &j.writes {
                    if w.mask == 0 || w.dst.cpu_ptr == 0 {
                        continue;
                    }
                    let v = match &w.src {
                        Src::Value(v) => *v,
                        Src::Slot(s) => s.read(),
                    }
                    .to_le_bytes();
                    let p = (w.dst.cpu_ptr + w.off) as *mut u8;
                    for (b, byte) in v.iter().enumerate() {
                        if w.mask & (1 << b) != 0 {
                            unsafe { p.add(b).write_volatile(*byte) };
                        }
                    }
                }
                ran += 1;
            }
            c.jobs = rest;
            crate::stats::count(crate::stats::TS_CPU_JOBS, ran);
        }
        // Owed entries of freed query heaps.
        if c.owed.len() > 64 {
            c.owed.retain(|_, (w, _)| w.strong_count() != 0);
            c.recount();
        }
        c.update_live();
    });
    std::sync::atomic::fence(Ordering::SeqCst);
}

/// GPU work about to write bytes [va, va + len) (a copy into a buffer): CPU jobs recorded earlier
/// don't write those bytes any more.
pub fn supersede(va: u64, len: u64) {
    if !cpu_mode() || spec_push(Op::Supersede { va, len }).is_none() || LIVE.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut c = cpu_lock();
    if !c.jobs.is_empty() {
        c.supersede(va, len);
    }
}

/// What a ResolveQueryData (an unpredicated buffer copy) has to do in cpu mode.
pub enum CpuPlan {
    /// No owed entry in the source range: an ordinary copy.
    Copy,
    /// The owed entries went to a CPU job; copy these (src offset, dst offset, size) on the GPU.
    Job(Vec<(u64, u64, u64)>),
    /// The owed entries have to be materialized into the query heap first (`Materialize::run`, with
    /// no encoder open), then an ordinary copy.
    Materialize(Materialize),
}

pub struct Materialize {
    ts: *const Timestamps,
    items: Vec<Item>,
}

impl Materialize {
    /// Later readers of the query heap have to wait on the blit stage.
    pub fn run(self, cb: &ProtocolObject<dyn MTL4CommandBuffer>) -> Result<(), &'static str> {
        crate::stats::count(crate::stats::TS_MATERIALIZED, self.items.len() as u64);
        unsafe { &*self.ts }.run(cb, self.items.iter())
    }
}

/// The parts of [src_offset, src_offset + size) between the owed entries `hits` (aligned, inside the
/// range), as (src offset, dst offset, size) copies.
fn between(hits: &[u64], src_offset: u64, dst_offset: u64, size: u64) -> Vec<(u64, u64, u64)> {
    let end = src_offset.saturating_add(size);
    let mut gpu = Vec::new();
    let mut at = src_offset;
    for o in hits {
        if *o > at {
            gpu.push((at, dst_offset + (at - src_offset), o - at));
        }
        at = o + 8;
    }
    if end > at {
        gpu.push((at, dst_offset + (at - src_offset), end - at));
    }
    gpu
}

/// ResolveQueryData from `src` (a query heap) in cpu mode. `readback`: the destination is a D3D12
/// READBACK heap (CPU-visible, read only by the CPU).
pub fn cpu_copy(cb: &ProtocolObject<dyn MTL4CommandBuffer>, src: &Arc<Buffer>, src_offset: u64, dst: &Arc<Buffer>, dst_offset: u64, size: u64, readback: bool) -> Result<CpuPlan, &'static str> {
    if let Some(plan) = spec_copy(cb, src, src_offset, dst, dst_offset, size, readback) {
        return plan;
    }
    let mut c = cpu_lock();
    let k = Arc::as_ptr(src) as usize;
    let Some((w, _)) = c.owed.get(&k) else { return Ok(CpuPlan::Copy) };
    if !w.ptr_eq(&Arc::downgrade(src)) {
        c.owed.remove(&k);
        c.recount();
        return Ok(CpuPlan::Copy);
    }
    let end = src_offset.saturating_add(size);
    let hits = c.hits(&[], src, src_offset, size);
    if hits.is_empty() {
        return Ok(CpuPlan::Copy);
    }
    let aligned = hits.iter().all(|o| *o >= src_offset && o + 8 <= end);
    if readback && aligned && dst.cpu_ptr != 0 {
        c.job(key(cb), src, src_offset, dst, dst_offset, size, &hits);
        c.update_live();
        return Ok(CpuPlan::Job(between(&hits, src_offset, dst_offset, size)));
    }
    // Materialize the owed entries into the query heap here.
    let map = &mut c.owed.get_mut(&k).unwrap().1;
    let mut items = Vec::with_capacity(hits.len());
    let mut ts_ptr: *const Timestamps = std::ptr::null();
    let mut cleared = 0;
    for o in &hits {
        let e = map.remove(o).unwrap();
        ts_ptr = e.at.ts;
        let ts = unsafe { &*e.at.ts };
        items.push(match e.value {
            Some(v) => {
                let slot = ts.next.fetch_add(1, Ordering::Relaxed) % SLOTS;
                unsafe { (ts.values.contents().as_ptr() as *mut u64).add(slot).write_volatile(v) };
                Item::Value { slot, dst: src.clone(), offset: *o }
            }
            None => {
                cleared += 1;
                if e.at.part.is_some() && !GPU_READER.swap(true, Ordering::Relaxed) {
                    eprintln!("m4dx: this game's GPU reads its timestamps: they end render passes again (M4DX_TS_MERGE=auto)");
                }
                Item::Stamp { slot: e.at.slot, dst: src.clone(), offset: *o }
            }
        });
    }
    c.unresolved -= cleared;
    c.update_live();
    Ok(CpuPlan::Materialize(Materialize { ts: ts_ptr, items }))
}

// ---- cpu mode on M4DX_QUEUE_THREADS helpers ------------------------------------------------------

/// What a helper thread's chunk does to the cpu-mode state, in recording order (module comment).
enum Op {
    Stamp { cb: usize, dst: Arc<Buffer>, offset: u64, at: Slot },
    /// A ResolveQueryData that saw the owed entries `hits` in its source range: a CPU job if there are
    /// any (only READBACK copies with aligned entries get here: others give the chunk back).
    Read { cb: usize, src: Arc<Buffer>, src_offset: u64, dst: Arc<Buffer>, dst_offset: u64, size: u64, hits: Vec<u64> },
    /// GPU work writing bytes [va, va + len).
    Supersede { va: u64, len: u64 },
}

/// A helper chunk's log, for `spec_apply` when the queue thread commits the chunk.
pub struct SpecLog(Vec<Op>);
unsafe impl Send for SpecLog {}

thread_local! {
    static SPEC: RefCell<Option<Vec<Op>>> = const { RefCell::new(None) };
}

/// On a helper thread, before it encodes a chunk: cpu-mode state changes go to the chunk's log.
pub fn spec_begin() {
    if cpu_mode() {
        SPEC.with(|s| *s.borrow_mut() = Some(Vec::new()));
    }
}

/// After the chunk (whatever its result): its log, None outside cpu mode.
pub fn spec_take() -> Option<SpecLog> {
    SPEC.with(|s| s.borrow_mut().take()).map(SpecLog)
}

/// Appends `op` to this thread's chunk log, or hands it back when there is none (apply it now).
fn spec_push(op: Op) -> Option<Op> {
    SPEC.with(|s| match s.borrow_mut().as_mut() {
        Some(v) => {
            v.push(op);
            None
        }
        None => Some(op),
    })
}

/// `cpu_copy` on a helper thread (None elsewhere): the plan from the shared owed entries plus the
/// chunk's own stamps, recorded for `spec_apply` to check. A read that would materialize returns
/// DEFERRED, so the queue thread encodes the chunk itself.
fn spec_copy(
    cb: &ProtocolObject<dyn MTL4CommandBuffer>,
    src: &Arc<Buffer>,
    src_offset: u64,
    dst: &Arc<Buffer>,
    dst_offset: u64,
    size: u64,
    readback: bool,
) -> Option<Result<CpuPlan, &'static str>> {
    let local: Vec<(usize, u64)> = SPEC.with(|s| {
        s.borrow().as_ref().map(|v| v.iter().filter_map(|op| if let Op::Stamp { dst, offset, .. } = op { Some((Arc::as_ptr(dst) as usize, *offset)) } else { None }).collect())
    })?;
    let hits = cpu_lock().hits(&local, src, src_offset, size);
    let end = src_offset.saturating_add(size);
    let plan = if hits.is_empty() {
        CpuPlan::Copy
    } else if readback && dst.cpu_ptr != 0 && hits.iter().all(|o| *o >= src_offset && o + 8 <= end) {
        CpuPlan::Job(between(&hits, src_offset, dst_offset, size))
    } else {
        return Some(Err(crate::queue::DEFERRED));
    };
    spec_push(Op::Read { cb: key(cb), src: src.clone(), src_offset, dst: dst.clone(), dst_offset, size, hits });
    Some(Ok(plan))
}

/// The queue thread commits a helper's chunk (in queue order, before its command buffers): applies
/// its log. False (nothing applied): a read in it would see other owed entries now than when it was
/// encoded (a chunk before it stamped or materialized them), so the chunk has to be encoded again.
pub fn spec_apply(log: Option<SpecLog>) -> bool {
    let Some(SpecLog(ops)) = log else { return true };
    if ops.is_empty() {
        return true;
    }
    let mut c = cpu_lock();
    let mut local: Vec<(usize, u64)> = Vec::new();
    for op in &ops {
        match op {
            Op::Stamp { dst, offset, .. } => local.push((Arc::as_ptr(dst) as usize, *offset)),
            Op::Read { src, src_offset, size, hits, .. } => {
                if c.hits(&local, src, *src_offset, *size) != *hits {
                    crate::stats::count(crate::stats::TS_SPEC_MISS, 1);
                    return false;
                }
            }
            Op::Supersede { .. } => {}
        }
    }
    for op in ops {
        match op {
            Op::Stamp { cb, dst, offset, at } => c.stamp(cb, &dst, offset, at),
            Op::Read { cb, src, src_offset, dst, dst_offset, size, hits } => {
                if !hits.is_empty() {
                    c.job(cb, &src, src_offset, &dst, dst_offset, size, &hits);
                }
            }
            Op::Supersede { va, len } => {
                if !c.jobs.is_empty() {
                    c.supersede(va, len);
                }
            }
        }
    }
    c.update_live();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_values() {
        assert_eq!(parse_merge(" reuse"), Merge::Reuse);
        assert_eq!(parse_merge("pass"), Merge::Pass);
        assert_eq!(parse_merge("0 "), Merge::Off);
        for v in ["", "auto ", "1", "on"] {
            assert_eq!(parse_merge(v), Merge::Auto);
        }
    }

    #[test]
    fn a_pass_is_split_by_its_draws() {
        assert_eq!(split(1000, 2000, 1, 4), 1250);
        assert_eq!(split(1000, 2000, 3, 4), 1750);
        // Before the first draw, after the last one, and what can't be split.
        assert_eq!(split(1000, 2000, 0, 4), 1000);
        assert_eq!(split(1000, 2000, 4, 4), 2000);
        for (from, end, at, total) in [(0, 2000, 1, 4), (2000, 2000, 1, 4), (3000, 2000, 1, 4), (1000, 2000, 0, 0)] {
            assert_eq!(split(from, end, at, total), end);
        }
        // Real tick counts don't overflow, and the order holds.
        let t = |at| split(u64::MAX - 40_000_000, u64::MAX, at, 3000);
        assert!((0..3000).all(|n| t(n) < t(n + 1)));
    }

    #[test]
    fn a_slot_is_shared_only_without_work_in_between() {
        work();
        assert_eq!(last_slot(1), None);
        LAST.with(|l| l.set(Some((1, 7))));
        // Again and again, but not from another command buffer.
        assert_eq!(last_slot(1), Some(7));
        assert_eq!(last_slot(1), Some(7));
        assert_eq!(last_slot(2), None);
        work();
        assert_eq!(last_slot(1), None);
    }
}
