// SPDX-License-Identifier: LGPL-3.0-or-later
//! GPU timestamps for D3D12 timestamp queries: a device-wide Metal 4 counter heap used as a ring.
//! EndQuery(TIMESTAMP) writes a slot at command-buffer level (Metal captures it after all earlier
//! work in the command buffer completes, as D3D12 does) and resolves it straight into the query
//! heap's buffer; ResolveQueryData stays a buffer copy. Values are GPU ticks at
//! `MTLDevice.queryTimestampFrequency`, which GetTimestampFrequency reports.
use std::sync::atomic::{AtomicUsize, Ordering};

use objc2::runtime::ProtocolObject;
use objc2_metal::*;

use crate::device::{Device, Mtl};

/// Slots in the ring. A slot is resolved right after it is written, in the same command buffer,
/// so it is free again once that command buffer has run; 4096 timestamps in flight is plenty.
pub const SLOTS: usize = 4096;
/// Fences ordering a slot's resolve after its write (reused round-robin).
const FENCES: usize = 256;

pub struct Timestamps {
    pub heap: Mtl<ProtocolObject<dyn MTL4CounterHeap>>,
    fences: Vec<Mtl<ProtocolObject<dyn MTLFence>>>,
    next: AtomicUsize,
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

    /// A free slot of the ring.
    pub fn next_slot(&self) -> usize {
        self.next.fetch_add(1, Ordering::Relaxed) % SLOTS
    }

    /// A fence (round-robin) for ordering resolves after the encoder that wrote their slots.
    pub fn fence(&self) -> &ProtocolObject<dyn MTLFence> {
        &self.fences[self.next.load(Ordering::Relaxed) % FENCES]
    }

    /// Resolves timestamps written inside an encoder that updated `fence` when it ended: one
    /// resolve per run of consecutive slots with consecutive destinations. Later readers of the
    /// destinations have to wait on the blit stage.
    pub fn resolve(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, fence: &ProtocolObject<dyn MTLFence>, written: &[(usize, u64)]) {
        resolve(&self.heap, cb, fence, written)
    }
}

/// See `Timestamps::resolve`.
pub fn resolve(heap: &ProtocolObject<dyn MTL4CounterHeap>, cb: &ProtocolObject<dyn MTL4CommandBuffer>, fence: &ProtocolObject<dyn MTLFence>, written: &[(usize, u64)]) {
    let mut i = 0;
    while i < written.len() {
        let (slot, dst) = written[i];
        let mut n = 1;
        while i + n < written.len() && written[i + n] == (slot + n, dst + 8 * n as u64) && slot + n < SLOTS {
            n += 1;
        }
        unsafe {
            cb.resolveCounterHeap_withRange_intoBuffer_waitFence_updateFence(
                heap,
                objc2_foundation::NSRange { location: slot, length: n },
                MTL4BufferRange { bufferAddress: dst, length: 8 * n as u64 },
                Some(fence),
                None,
            )
        };
        i += n;
    }
}

impl Timestamps {
    /// Writes a GPU timestamp into `cb` once all earlier work in it is done, and resolves it
    /// (8 bytes) to `dst`. No encoder may be open on `cb`. Later readers of `dst` have to wait on
    /// the blit stage.
    pub fn write(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, dst: u64) -> Result<(), &'static str> {
        let (slot, fence) = self.slot();
        unsafe { cb.writeTimestampIntoHeap_atIndex(&self.heap, slot) };
        // The resolve has to see the write: an encoder that waits for all earlier work on the
        // queue and then updates the fence the resolve waits for.
        let enc = cb.computeCommandEncoder().ok_or("no compute encoder")?;
        enc.barrierAfterQueueStages_beforeStages_visibilityOptions(MTLStages::All, MTLStages::Dispatch, MTL4VisibilityOptions::Device);
        enc.updateFence_afterEncoderStages(fence, MTLStages::Dispatch);
        enc.endEncoding();
        unsafe {
            cb.resolveCounterHeap_withRange_intoBuffer_waitFence_updateFence(
                &self.heap,
                objc2_foundation::NSRange { location: slot, length: 1 },
                MTL4BufferRange { bufferAddress: dst, length: 8 },
                Some(fence),
                None,
            )
        };
        Ok(())
    }
}
