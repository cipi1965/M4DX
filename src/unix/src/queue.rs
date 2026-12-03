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
use crate::pipeline::{MAX_VERTEX_BUFFERS, Pipeline, VERTEX_BUFFER_BASE};
use crate::wire;

pub struct Queue {
    pub device: Arc<Device>,
    pub mtl: Mtl<ProtocolObject<dyn MTL4CommandQueue>>,
    /// Bindings for draws (vertex buffers, top-level argument buffer). Used under the state lock.
    table: Mtl<ProtocolObject<dyn MTL4ArgumentTable>>,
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
        let td = MTL4ArgumentTableDescriptor::new();
        td.setMaxBufferBindCount(31);
        td.setSupportAttributeStrides(true);
        let table = device.mtl.newArgumentTableWithDescriptor_error(&td).ok()?;
        Some(Queue {
            device: device.clone(),
            mtl: Mtl(mtl),
            table: Mtl(table),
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
        let mut it = Interp::default();
        while bytes.len() >= size_of::<wire::m4dx_cmd_header>() {
            let h: wire::m4dx_cmd_header = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const _) };
            let size = h.size as usize;
            if size < size_of::<wire::m4dx_cmd_header>() || size > bytes.len() {
                return Err("corrupt command stream");
            }
            let rec = &bytes[..size];
            match h.op as u32 {
                wire::M4DX_OP_CLEAR_RTV => {
                    it.end_encoder();
                    self.encode_clear_rtv(cb, &read::<wire::m4dx_cmd_clear_rtv>(rec)?);
                }
                wire::M4DX_OP_SET_RENDER_TARGETS => {
                    it.end_encoder();
                    it.rts = Some(read::<wire::m4dx_cmd_set_render_targets>(rec)?);
                }
                wire::M4DX_OP_SET_PIPELINE => {
                    let c = read::<wire::m4dx_cmd_set_handle>(rec)?;
                    it.pipeline = unsafe { handles::pipeline(c.handle) };
                }
                wire::M4DX_OP_SET_VIEWPORTS => it.viewports = Some(read::<wire::m4dx_cmd_set_viewports>(rec)?),
                wire::M4DX_OP_SET_SCISSORS => it.scissors = Some(read::<wire::m4dx_cmd_set_scissors>(rec)?),
                wire::M4DX_OP_SET_TOPOLOGY => it.topology = read::<wire::m4dx_cmd_set_u32>(rec)?.value,
                wire::M4DX_OP_SET_VERTEX_BUFFERS => {
                    let c = read::<wire::m4dx_cmd_set_vertex_buffers>(rec)?;
                    for i in 0..c.count.min(32) as usize {
                        let slot = c.start as usize + i;
                        if slot < it.vbs.len() {
                            it.vbs[slot] = c.vb[i];
                        }
                    }
                }
                wire::M4DX_OP_DRAW => {
                    let c = read::<wire::m4dx_cmd_draw>(rec)?;
                    self.encode_draw(cb, &mut it, &c);
                }
                // Barriers are hints; hazards are tracked by the layer (P5). The reference
                // interpreter puts a full queue barrier in front of every encoder instead.
                wire::M4DX_OP_BARRIER | wire::M4DX_OP_NOP => {}
                _ => return Err("unknown command"),
            }
            bytes = &bytes[size..];
        }
        it.end_encoder();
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

    /// Opens a render encoder for the bound render targets (Load/Store everything).
    fn begin_render(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp) -> bool {
        let Some(rts) = &it.rts else { return false };
        let rp = MTL4RenderPassDescriptor::new();
        let (mut w, mut h) = (u32::MAX, u32::MAX);
        for i in 0..rts.count.min(8) as usize {
            let v = &rts.rt[i];
            let Some(tex) = (unsafe { handles::texture(v.texture) }) else { continue };
            let att = unsafe { rp.colorAttachments().objectAtIndexedSubscript(i) };
            att.setTexture(Some(&tex.mtl));
            att.setLevel(v.mip as _);
            att.setSlice(v.slice as _);
            att.setLoadAction(MTLLoadAction::Load);
            att.setStoreAction(MTLStoreAction::Store);
            w = w.min(tex.width >> v.mip);
            h = h.min(tex.height >> v.mip);
        }
        if rts.has_depth != 0 {
            if let Some(tex) = unsafe { handles::texture(rts.depth.texture) } {
                let da = rp.depthAttachment();
                da.setTexture(Some(&tex.mtl));
                da.setLoadAction(MTLLoadAction::Load);
                da.setStoreAction(MTLStoreAction::Store);
                if tex.mtl.pixelFormat() == MTLPixelFormat::Depth32Float_Stencil8 {
                    let sa = rp.stencilAttachment();
                    sa.setTexture(Some(&tex.mtl));
                    sa.setLoadAction(MTLLoadAction::Load);
                    sa.setStoreAction(MTLStoreAction::Store);
                }
                w = w.min(tex.width);
                h = h.min(tex.height);
            }
        }
        if w == u32::MAX {
            return false;
        }
        rp.setRenderTargetWidth(w as _);
        rp.setRenderTargetHeight(h as _);
        let Some(enc) = cb.renderCommandEncoderWithDescriptor(&rp) else { return false };
        full_barrier(ProtocolObject::from_ref(&*enc));
        it.rt_size = (w, h);
        it.enc = Some(enc);
        true
    }

    fn encode_draw(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp, c: &wire::m4dx_cmd_draw) {
        let Some(p) = it.pipeline.clone() else { return };
        if it.enc.is_none() && !self.begin_render(cb, it) {
            return;
        }
        let enc = it.enc.as_ref().unwrap();
        enc.setRenderPipelineState(&p.state);
        if let Some(ds) = &p.depth_stencil {
            enc.setDepthStencilState(Some(ds));
        }
        enc.setCullMode(p.cull);
        enc.setFrontFacingWinding(if p.front_ccw { MTLWinding::CounterClockwise } else { MTLWinding::Clockwise });
        enc.setTriangleFillMode(p.fill);
        enc.setDepthBias_slopeScale_clamp(p.depth_bias.0, p.depth_bias.1, p.depth_bias.2);
        enc.setDepthClipMode(if p.depth_clip { MTLDepthClipMode::Clip } else { MTLDepthClipMode::Clamp });
        if let Some(v) = &it.viewports {
            let mut vps: Vec<MTLViewport> = (0..v.count.clamp(1, 16) as usize)
                .map(|i| {
                    let q = &v.vp[i];
                    MTLViewport { originX: q.x as f64, originY: q.y as f64, width: q.w as f64, height: q.h as f64, znear: q.min_depth as f64, zfar: q.max_depth as f64 }
                })
                .collect();
            unsafe { enc.setViewports_count(std::ptr::NonNull::new(vps.as_mut_ptr()).unwrap(), vps.len()) };
        }
        // D3D12 always scissors; Metal rects must lie inside the render target.
        let (w, h) = (it.rt_size.0 as i64, it.rt_size.1 as i64);
        let mut rects: Vec<MTLScissorRect> = match &it.scissors {
            Some(s) => (0..s.count.clamp(1, 16) as usize)
                .map(|i| {
                    let r = &s.rect[i];
                    let (l, t) = ((r.left as i64).clamp(0, w), (r.top as i64).clamp(0, h));
                    let (rr, b) = ((r.right as i64).clamp(l, w), (r.bottom as i64).clamp(t, h));
                    MTLScissorRect { x: l as _, y: t as _, width: (rr - l) as _, height: (b - t) as _ }
                })
                .collect(),
            None => vec![MTLScissorRect { x: 0, y: 0, width: 0, height: 0 }],
        };
        unsafe { enc.setScissorRects_count(std::ptr::NonNull::new(rects.as_mut_ptr()).unwrap(), rects.len()) };
        for (i, vb) in it.vbs.iter().enumerate().take(MAX_VERTEX_BUFFERS) {
            if vb.gpu_va != 0 {
                unsafe { self.table.setAddress_attributeStride_atIndex(vb.gpu_va, vb.stride as _, VERTEX_BUFFER_BASE + i) };
            }
        }
        enc.setArgumentTable_atStages(&self.table, MTLRenderStages::Vertex | MTLRenderStages::Fragment);
        if p.needs_draw_params {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| eprintln!("m4dx: shader needs MSC draw params (not bound yet, P2)"));
        }
        let prim = match it.topology {
            1 => MTLPrimitiveType::Point,
            2 => MTLPrimitiveType::Line,
            3 => MTLPrimitiveType::LineStrip,
            5 => MTLPrimitiveType::TriangleStrip,
            _ => MTLPrimitiveType::Triangle,
        };
        unsafe {
            enc.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                prim, c.start_vertex as _, c.vertex_count as _, c.instance_count as _, c.start_instance as _,
            )
        };
    }
}

/// Per-command-list state of the reference interpreter.
#[derive(Default)]
struct Interp {
    rts: Option<wire::m4dx_cmd_set_render_targets>,
    pipeline: Option<Arc<Pipeline>>,
    viewports: Option<wire::m4dx_cmd_set_viewports>,
    scissors: Option<wire::m4dx_cmd_set_scissors>,
    topology: u32,
    vbs: [wire::m4dx_vertex_buffer_view; 32],
    enc: Option<Retained<ProtocolObject<dyn MTL4RenderCommandEncoder>>>,
    rt_size: (u32, u32),
}

impl Interp {
    fn end_encoder(&mut self) {
        if let Some(e) = self.enc.take() {
            e.endEncoding();
        }
    }
}

fn read<T: Copy>(rec: &[u8]) -> Result<T, &'static str> {
    if rec.len() < size_of::<T>() {
        return Err("short command record");
    }
    Ok(unsafe { std::ptr::read_unaligned(rec.as_ptr() as *const T) })
}

/// Reference-interpreter sync: wait for everything earlier on the queue.
pub fn full_barrier(enc: &ProtocolObject<dyn MTL4CommandEncoder>) {
    enc.barrierAfterQueueStages_beforeStages_visibilityOptions(MTLStages::All, MTLStages::All, MTL4VisibilityOptions::Device);
}
