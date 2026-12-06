// SPDX-License-Identifier: LGPL-3.0-or-later
//! GPU timestamps for D3D12 timestamp queries: a device-wide Metal 4 counter heap used as a ring.
//!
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
//! `M4DX_TS_RESOLVE=now` (or `=0`): resolve each timestamp right after writing it, as before.
//! Values are GPU ticks at `MTLDevice.queryTimestampFrequency`, which GetTimestampFrequency reports.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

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

/// M4DX_TS_RESOLVE=now or =0: resolve each timestamp right after writing it (the old behaviour).
fn resolve_now() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_TS_RESOLVE").is_ok_and(|v| v == "now" || v == "0"))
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
        let fences = (0..FENCES).map(|_| device.mtl.newFence().map(Mtl)).collect::<Option<Vec<_>>>().ok_or("fences")?;
        Ok(Timestamps { heap: Mtl(heap), scratch: Mtl(scratch), fences, next: AtomicUsize::new(0), next_fence: AtomicUsize::new(0) })
    }

    fn fence(&self) -> &ProtocolObject<dyn MTLFence> {
        &self.fences[self.next_fence.fetch_add(1, Ordering::Relaxed) % FENCES]
    }

    /// Writes a GPU timestamp into `cb` once all earlier work in it is done; its 8 bytes reach the
    /// query heap entry when `cb` ends or is flushed (`flush`, `end`). No encoder may be open on
    /// `cb`. Returns whether it was resolved already (M4DX_TS_RESOLVE=now): then later readers of
    /// the entry have to wait on the blit stage.
    pub fn write(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, dst: &Arc<Buffer>, offset: u64) -> Result<bool, &'static str> {
        let slot = self.next.fetch_add(1, Ordering::Relaxed) % SLOTS;
        unsafe { cb.writeTimestampIntoHeap_atIndex(&self.heap, slot) };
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
            let enc = cb.computeCommandEncoder().ok_or("no compute encoder")?;
            crate::needed::log("ts", MTLStages::All.0, MTLStages::Dispatch.0, crate::needed::WHY_TS);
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
        let enc = cb.computeCommandEncoder().ok_or("no compute encoder")?;
        if runs.is_empty() {
            crate::needed::log("ts", MTLStages::All.0, MTLStages::Blit.0, crate::needed::WHY_TS);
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
                Item::Copy { src, src_offset, dst, dst_offset, size } => {
                    if unordered {
                        crate::needed::log("ts", MTLStages::Blit.0, MTLStages::Blit.0, crate::needed::WHY_TS);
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
