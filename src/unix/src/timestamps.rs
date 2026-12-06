// SPDX-License-Identifier: LGPL-3.0-or-later
//! GPU timestamps for D3D12 timestamp queries: a device-wide Metal 4 counter heap used as a ring.
//! EndQuery(TIMESTAMP) writes a slot at command-buffer level (Metal captures it after all earlier
//! work in the command buffer completes, as D3D12 does). The slot is resolved into the query heap's
//! buffer later, once per command buffer: at its end (`end`), or earlier where the stream copies
//! query data (`flush`, before ResolveQueryData's buffer copy). A resolve in the middle of a command
//! buffer stalls the GPU: about 32 us each on the M5 Max (bench/kickbench.m), and HZD makes 14
//! timestamp queries per frame. `M4DX_TS_RESOLVE=now`: resolve right after each write, as before.
//! Values are GPU ticks at `MTLDevice.queryTimestampFrequency`, which GetTimestampFrequency reports.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use objc2::runtime::ProtocolObject;
use objc2_metal::*;

use crate::device::{Device, Mtl};

/// Slots in the ring. A slot is resolved in the command buffer that writes it, so it is free again
/// once that command buffer has run; 4096 timestamps in flight is plenty.
const SLOTS: usize = 4096;
/// Fences ordering a slot's resolve after its write (reused round-robin).
const FENCES: usize = 256;

pub struct Timestamps {
    pub heap: Mtl<ProtocolObject<dyn MTL4CounterHeap>>,
    fences: Vec<Mtl<ProtocolObject<dyn MTLFence>>>,
    next: AtomicUsize,
}

/// Written but not yet resolved timestamps: (command buffer, timestamps, slot, destination address).
/// A command buffer is encoded by one thread from begin to end, but different command buffers are
/// encoded on different threads (queue thread, M4DX_QUEUE_THREADS helpers), hence the lock. Entries
/// are few (HZD: 14 per frame).
struct Pending {
    cb: usize,
    ts: *const Timestamps,
    slot: usize,
    dst: u64,
}
unsafe impl Send for Pending {}
static PENDING: Mutex<Vec<Pending>> = Mutex::new(Vec::new());
/// Entries of command buffers that were dropped without ending (an encode attempt that is retried
/// later) are never taken; past this many, the oldest go.
const PENDING_MAX: usize = 1024;

/// M4DX_TS_RESOLVE=now: resolve each timestamp right after writing it (the old behaviour).
fn resolve_now() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_TS_RESOLVE").is_ok_and(|v| v == "now"))
}

fn key(cb: &ProtocolObject<dyn MTL4CommandBuffer>) -> usize {
    cb as *const _ as *const u8 as usize
}

/// Whether `cb` has timestamps waiting to be resolved.
pub fn pending(cb: &ProtocolObject<dyn MTL4CommandBuffer>) -> bool {
    let k = key(cb);
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|p| p.cb == k)
}

/// Resolves `cb`'s pending timestamps into their query heaps now. No encoder may be open on `cb`.
/// Later readers of the destinations have to wait on the blit stage.
pub fn flush(cb: &ProtocolObject<dyn MTL4CommandBuffer>) -> Result<(), &'static str> {
    let k = key(cb);
    let mine: Vec<Pending> = {
        let mut v = PENDING.lock().unwrap_or_else(|e| e.into_inner());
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
        ts.resolve(cb, mine[i..j].iter().map(|p| (p.slot, p.dst)))?;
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
unsafe impl Send for Timestamps {}
unsafe impl Sync for Timestamps {}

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
        let fences = (0..FENCES).map(|_| device.mtl.newFence().map(Mtl)).collect::<Option<Vec<_>>>().ok_or("fences")?;
        Ok(Timestamps { heap: Mtl(heap), fences, next: AtomicUsize::new(0) })
    }

    /// The next slot and the fence that orders its resolve.
    pub fn slot(&self) -> (usize, &ProtocolObject<dyn MTLFence>) {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        (n % SLOTS, &self.fences[n % FENCES])
    }

    /// Writes a GPU timestamp into `cb` once all earlier work in it is done; its 8 bytes reach `dst`
    /// when `cb` ends or is flushed (`flush`, `end`). No encoder may be open on `cb`. Returns whether
    /// it was resolved already (M4DX_TS_RESOLVE=now): then later readers of `dst` have to wait on the
    /// blit stage.
    pub fn write(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, dst: u64) -> Result<bool, &'static str> {
        let (slot, _) = self.slot();
        unsafe { cb.writeTimestampIntoHeap_atIndex(&self.heap, slot) };
        if resolve_now() {
            self.resolve(cb, std::iter::once((slot, dst)))?;
            return Ok(true);
        }
        let mut v = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        if v.len() >= PENDING_MAX {
            v.remove(0);
        }
        v.push(Pending { cb: key(cb), ts: self, slot, dst });
        Ok(false)
    }

    /// Resolves written slots into their destinations, in `cb` at its current position. Runs of
    /// consecutive slots with consecutive destinations are resolved with one call.
    fn resolve(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, slots: impl Iterator<Item = (usize, u64)>) -> Result<(), &'static str> {
        let mut runs: Vec<(usize, u64, usize)> = Vec::new();
        for (slot, dst) in slots {
            match runs.last_mut() {
                Some((s, d, n)) if *s + *n == slot && *d + 8 * *n as u64 == dst => *n += 1,
                _ => runs.push((slot, dst, 1)),
            }
        }
        if runs.is_empty() {
            return Ok(());
        }
        // The resolves have to see the writes: an encoder that waits for all earlier work on the
        // queue and then updates the fence the resolves wait for.
        let (_, fence) = self.slot();
        let enc = cb.computeCommandEncoder().ok_or("no compute encoder")?;
        enc.barrierAfterQueueStages_beforeStages_visibilityOptions(MTLStages::All, MTLStages::Dispatch, MTL4VisibilityOptions::Device);
        enc.updateFence_afterEncoderStages(fence, MTLStages::Dispatch);
        enc.endEncoding();
        for (slot, dst, n) in runs {
            unsafe {
                cb.resolveCounterHeap_withRange_intoBuffer_waitFence_updateFence(
                    &self.heap,
                    objc2_foundation::NSRange { location: slot, length: n },
                    MTL4BufferRange { bufferAddress: dst, length: 8 * n as u64 },
                    Some(fence),
                    None,
                )
            };
        }
        Ok(())
    }
}
