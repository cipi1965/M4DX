// SPDX-License-Identifier: LGPL-2.1-or-later
//! ID3D12CommandQueue: turns recorded command streams into Metal 4 command buffers.
//!
//! P1 runs in "reference interpreter" mode (PLAN 3.7): one Metal encoder per recorded
//! operation, with a full queue barrier in front of each encoder. Correct but slow on
//! purpose; the planner (P5/P6) replaces this.
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, MutexGuard};

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::*;

use crate::device::{Device, Mtl};
use crate::handles;
use crate::wire;

pub struct Queue {
    pub device: Arc<Device>,
    pub mtl: Mtl<ProtocolObject<dyn MTL4CommandQueue>>,
    state: Mutex<QueueState>,
}

pub struct QueueState {
    /// GPU timeline of this queue: value N is signalled after the Nth commit completes.
    timeline: Mtl<ProtocolObject<dyn MTLSharedEvent>>,
    next_value: u64,
    /// Command allocators with the timeline value after which they can be reset.
    allocators: Vec<(Mtl<ProtocolObject<dyn MTL4CommandAllocator>>, u64)>,
}

impl Queue {
    pub fn create(device: &Arc<Device>) -> Option<Queue> {
        let mtl = device.mtl.newMTL4CommandQueue()?;
        mtl.addResidencySet(&device.residency);
        let timeline = device.mtl.newSharedEvent()?;
        Some(Queue {
            device: device.clone(),
            mtl: Mtl(mtl),
            state: Mutex::new(QueueState { timeline: Mtl(timeline), next_value: 0, allocators: Vec::new() }),
        })
    }

    pub fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap()
    }

    /// Starts a command buffer on a free allocator. Call with the queue state locked.
    pub fn begin(&self, st: &mut QueueState) -> Option<Retained<ProtocolObject<dyn MTL4CommandBuffer>>> {
        self.device.commit_residency();
        let done = st.timeline.signaledValue();
        let idx = match st.allocators.iter().position(|(_, retire)| *retire <= done) {
            Some(i) => i,
            None => {
                st.allocators.push((Mtl(self.device.mtl.newCommandAllocator()?), 0));
                st.allocators.len() - 1
            }
        };
        let alloc = &st.allocators[idx].0;
        alloc.reset();
        let cb = self.device.mtl.newCommandBuffer()?;
        cb.beginCommandBufferWithAllocator(alloc);
        st.allocators[idx].1 = st.next_value + 1;
        Some(cb)
    }

    /// Ends and commits a command buffer started with `begin`, then advances the timeline.
    pub fn end_and_commit(&self, st: &mut QueueState, cb: &ProtocolObject<dyn MTL4CommandBuffer>) {
        cb.endCommandBuffer();
        let mut ptr = NonNull::from(cb);
        unsafe { self.mtl.commit_count(NonNull::from(&mut ptr), 1) };
        st.next_value += 1;
        self.mtl.signalEvent_value(ProtocolObject::from_ref(&*st.timeline.0), st.next_value);
    }

    pub fn submit(&self, lists: &[wire::m4dx_cmd_list]) -> Result<(), &'static str> {
        let mut st = self.lock();
        let cb = self.begin(&mut st).ok_or("no command buffer")?;
        for list in lists {
            if list.data == 0 || list.size == 0 {
                continue;
            }
            let bytes = unsafe { std::slice::from_raw_parts(list.data as *const u8, list.size as usize) };
            self.encode_stream(&cb, bytes)?;
        }
        self.end_and_commit(&mut st, &cb);
        Ok(())
    }

    fn encode_stream(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, mut bytes: &[u8]) -> Result<(), &'static str> {
        while bytes.len() >= size_of::<wire::m4dx_cmd_header>() {
            let h: wire::m4dx_cmd_header = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const _) };
            let size = h.size as usize;
            if size < size_of::<wire::m4dx_cmd_header>() || size > bytes.len() {
                return Err("corrupt command stream");
            }
            match h.op as u32 {
                wire::M4DX_OP_CLEAR_RTV if size >= size_of::<wire::m4dx_cmd_clear_rtv>() => {
                    let c: wire::m4dx_cmd_clear_rtv = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const _) };
                    self.encode_clear_rtv(cb, &c);
                }
                // Barriers are hints; hazards are tracked by the layer (P5). P1 puts a full
                // queue barrier in front of every encoder instead.
                wire::M4DX_OP_BARRIER | wire::M4DX_OP_NOP => {}
                _ => return Err("unknown command"),
            }
            bytes = &bytes[size..];
        }
        Ok(())
    }

    fn encode_clear_rtv(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, c: &wire::m4dx_cmd_clear_rtv) {
        let Some(tex) = (unsafe { handles::texture(c.texture) }) else { return };
        let rp = MTL4RenderPassDescriptor::new();
        let att = unsafe { rp.colorAttachments().objectAtIndexedSubscript(0) };
        att.setTexture(Some(&tex.mtl));
        att.setLevel(c.mip as _);
        att.setSlice(c.slice as _);
        att.setLoadAction(MTLLoadAction::Clear);
        att.setStoreAction(MTLStoreAction::Store);
        att.setClearColor(MTLClearColor { red: c.rgba[0] as f64, green: c.rgba[1] as f64, blue: c.rgba[2] as f64, alpha: c.rgba[3] as f64 });
        let Some(enc) = cb.renderCommandEncoderWithDescriptor(&rp) else { return };
        full_barrier(ProtocolObject::from_ref(&*enc));
        enc.endEncoding();
    }
}

/// Reference-interpreter sync: wait for everything earlier on the queue.
pub fn full_barrier(enc: &ProtocolObject<dyn MTL4CommandEncoder>) {
    enc.barrierAfterQueueStages_beforeStages_visibilityOptions(MTLStages::All, MTLStages::All, MTL4VisibilityOptions::Device);
}
