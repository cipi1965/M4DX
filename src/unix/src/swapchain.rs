// SPDX-License-Identifier: LGPL-3.0-or-later
//! DXGI swapchain on a CAMetalLayer.
//!
//! Back buffers are our own textures (D3D12 back buffers are persistent resources, Metal
//! drawables are not). Present draws the back buffer into the next drawable with a tiny
//! full-screen pass, which also converts formats CAMetalLayer can't display (RGBA8).
//!
//! The CAMetalLayer and the view that shows it come from `macview` (CrossOver's `macdrv_functions`, or
//! AppKit on a winemac without them).
use std::ffi::c_void;
use std::sync::{Arc, Mutex};

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::CGSize;
use objc2_foundation::NSString;
use objc2_metal::*;
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};

use crate::device::{Mtl, Texture};
use crate::formats::drawable_format;
use crate::queue::{Queue, full_barrier};

const PRESENT_MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;
struct V { float4 pos [[position]]; float2 uv; };
vertex V m4dx_present_vs(uint vid [[vertex_id]]) {
    float2 p = float2((vid << 1) & 2, vid & 2);
    V o; o.pos = float4(p * 2.0 - 1.0, 0.0, 1.0); o.uv = float2(p.x, 1.0 - p.y); return o;
}
fragment float4 m4dx_present_fs(V in [[stage_in]], texture2d<float> t [[texture(0)]]) {
    constexpr sampler s(filter::linear, address::clamp_to_edge);
    return t.sample(s, in.uv);
}
"#;

pub struct Swapchain {
    pub queue: Arc<Queue>,
    pub back_buffers: Mutex<Vec<Arc<Texture>>>,
    /// None: offscreen (frame replay), Present only advances the frame count.
    layer: Option<Mtl<CAMetalLayer>>,
    /// The view holding `layer` (None offscreen); dropped after `Drop::drop`, so after the verify check.
    view: Option<crate::macview::MetalView>,
    present: Mutex<PresentState>,
}

struct PresentState {
    pipeline: Mtl<ProtocolObject<dyn MTLRenderPipelineState>>,
    table: Mtl<ProtocolObject<dyn MTL4ArgumentTable>>,
    display_sync: bool,
    frame: u64,
    drawable_format: MTLPixelFormat,
    /// M4DX_PRESENT_VERIFY=1: what each present showed, read back once its command buffer completed.
    verify: Option<Verify>,
    /// M4DX_STEREO=reproject: the per-eye compose (made at the first stereo present).
    reproject: Option<crate::stereo_reproject::Reproject>,
    /// SetColorSpace1/SetHDRMetaData with M4DX_HDR=1 (hdr.rs); SDR otherwise.
    hdr: crate::hdr::State,
}

/// M4DX_PRESENT_VERIFY=1 (tests): the present command buffer also copies the back buffer's centre texel
/// (the one actually sampled for the drawable, after the same barrier) into a slot of a shared buffer.
/// Each completed slot is checked against the sequence tests/presentbench (ORDER=1) renders: red + 256 *
/// green (8-bit UNORM) counts the frames, so every present must show the previous one's value + 1. A
/// mismatch is a stale, repeated or out-of-order frame on screen. Results go to stderr.
struct Verify {
    buf: crate::device::Buffer,
    /// (present number, slot, timeline value of its command buffer)
    pending: std::collections::VecDeque<(u64, usize, u64)>,
    next: u64,
    last: Option<u32>,
    checked: u64,
    bad: u64,
}

const VERIFY_SLOTS: usize = 256;

fn present_verify() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("M4DX_PRESENT_VERIFY").is_ok_and(|v| v.trim() == "1"))
}

impl Verify {
    fn new(device: &Arc<crate::device::Device>) -> Option<Verify> {
        let buf = crate::device::Buffer::create(device, (VERIFY_SLOTS * 4) as u64, crate::wire::M4DX_HEAP_READBACK)?;
        Some(Verify { buf, pending: Default::default(), next: 0, last: None, checked: 0, bad: 0 })
    }

    /// Checks every present whose command buffer the GPU has passed (`done`).
    fn poll(&mut self, done: u64) {
        while let Some(&(n, slot, v)) = self.pending.front() {
            if v > done {
                break;
            }
            self.pending.pop_front();
            let px = unsafe { std::ptr::read_volatile((self.buf.cpu_ptr as *const u32).add(slot)) };
            let val = (px & 0xff) | ((px >> 8) & 0xff) << 8;
            self.checked += 1;
            if let Some(prev) = self.last {
                let want = (prev + 1) & 0xffff;
                if val != want {
                    self.bad += 1;
                    if self.bad <= 20 {
                        eprintln!("m4dx: present-verify: present {n} shows frame {val}, expected {want} (texel {px:#010x})");
                    }
                }
            }
            self.last = Some(val);
        }
    }
}

/// `M4DX_ALLOW_TEARING=1`: SyncInterval 0 presents without display sync (tears in fullscreen).
fn allow_tearing() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("M4DX_ALLOW_TEARING").is_ok_and(|v| v == "1"))
}

impl Swapchain {
    pub fn create(queue: &Arc<Queue>, hwnd: u64, w: u32, h: u32, dxgi_format: u32, count: u32) -> Result<Swapchain, &'static str> {
        let device = &queue.device;
        let (view, layer) = crate::macview::MetalView::create(hwnd, Retained::as_ptr(&device.mtl.0) as *mut c_void)?;
        let dfmt = drawable_format(dxgi_format);
        layer.setDevice(Some(&device.mtl));
        layer.setPixelFormat(dfmt);
        layer.setFramebufferOnly(true);
        layer.setDrawableSize(CGSize { width: (w * crate::stereo::eyes()) as f64, height: h as f64 });
        layer.setMaximumDrawableCount(3);
        layer.setDisplaySyncEnabled(true);
        view.layer_configured();
        queue.mtl.addResidencySet(&layer.residencySet());

        let back_buffers = make_back_buffers(device, w, h, dxgi_format, count)?;
        let pipeline = present_pipeline(device, dfmt)?;
        let td = MTL4ArgumentTableDescriptor::new();
        td.setMaxTextureBindCount(1);
        let table = device.mtl.newArgumentTableWithDescriptor_error(&td).map_err(|_| "argument table failed")?;
        // The UI cut runs for the modes whose present ends its frame (stereo_cut::end_frame).
        if crate::stereo::eyes() == 2 && (crate::stereo::mode() == crate::stereo::Mode::Reproject || crate::stereo_compare::frame().is_some()) {
            crate::stereo_cut::set_queue(Arc::as_ptr(queue) as usize);
        }

        Ok(Swapchain {
            queue: queue.clone(),
            back_buffers: Mutex::new(back_buffers),
            layer: Some(Mtl(layer)),
            view: Some(view),
            present: Mutex::new(PresentState {
                pipeline: Mtl(pipeline),
                table: Mtl(table),
                display_sync: true,
                frame: 0,
                drawable_format: dfmt,
                verify: if present_verify() { Verify::new(device) } else { None },
                reproject: None,
                hdr: Default::default(),
            }),
        })
    }

    /// A swapchain without a window (frame replay): back buffers only; the replayer reads them at Present.
    pub fn create_offscreen(queue: &Arc<Queue>, w: u32, h: u32, dxgi_format: u32, count: u32) -> Result<Swapchain, &'static str> {
        let device = &queue.device;
        let dfmt = drawable_format(dxgi_format);
        let back_buffers = make_back_buffers(device, w, h, dxgi_format, count)?;
        let pipeline = present_pipeline(device, dfmt)?;
        let td = MTL4ArgumentTableDescriptor::new();
        td.setMaxTextureBindCount(1);
        let table = device.mtl.newArgumentTableWithDescriptor_error(&td).map_err(|_| "argument table failed")?;
        Ok(Swapchain {
            queue: queue.clone(),
            back_buffers: Mutex::new(back_buffers),
            layer: None,
            view: None,
            present: Mutex::new(PresentState {
                pipeline: Mtl(pipeline),
                table: Mtl(table),
                display_sync: true,
                frame: 0,
                drawable_format: dfmt,
                verify: None,
                reproject: None,
                hdr: Default::default(),
            }),
        })
    }

    pub fn present(self: &Arc<Self>, index: u32, sync_interval: u32) -> Result<(), &'static str> {
        if self.layer.is_none() {
            return Ok(());
        }
        let back = self.back_buffers.lock().unwrap().get(index as usize).cloned().ok_or("bad back buffer index")?;
        let frame = {
            let mut ps = self.present.lock().unwrap();
            ps.frame += 1;
            ps.frame
        };
        // Re-fit the Metal view now and then (window style/size changes happen after swapchain creation).
        if frame % 120 == 0 {
            if let Some(v) = &self.view {
                v.refit();
            }
        }
        let capturing = capture_frame() == Some(frame);
        if capturing {
            self.capture(&back, frame);
        }
        // M4DX_PRESENT_ASYNC=1 (queue mode): the present is one more op on the queue's thread, after the
        // ExecuteCommandLists/Signal calls before it, so the caller returns at once instead of waiting
        // for the thread to encode them (queue_drain) and for a drawable. Frame pacing is unchanged: DXGI
        // signals its frame-latency fence on the queue right after, which runs after this op.
        if present_async() && crate::encode_pool::deferred_submit() && !crate::capture::on() && !capturing {
            self.queue.enqueue(crate::queue::DeferredOp::Present(self.clone(), back, sync_interval));
            return Ok(());
        }
        self.present_now(&back, sync_interval, false)
    }

    /// M4DX_CAPTURE_FRAME: waits for the GPU and writes the back buffer about to be presented.
    fn capture(&self, back: &Texture, n: u64) {
        let st = self.queue.lock();
        self.queue.wait_idle(&st);
        drop(st);
        // M4DX_DUMP_TEXTURES=dir: also dump every live texture of the native size given as
        // M4DX_DUMP_SIZE=WxH (default: the back buffer's size).
        if let Some(dir) = std::env::var("M4DX_DUMP_TEXTURES").ok() {
            let (w, h) = std::env::var("M4DX_DUMP_SIZE")
                .ok()
                .and_then(|s| s.split_once('x').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?))))
                .unwrap_or((back.width, back.height));
            crate::device::debug_dump_textures(&dir, w, h);
        }
        if crate::env_flags::verify_copies() {
            crate::queue::recheck_copies();
        }
        let path = std::env::var("M4DX_CAPTURE_PATH").unwrap_or_else(|_| "/tmp/m4dx-capture.bmp".into());
        match self.queue.device.debug_read_image(back) {
            Some(px) => match crate::device::write_bmp(&path, back.width, back.height, &px) {
                Ok(()) => eprintln!("m4dx: captured frame {n} to {path}"),
                Err(e) => eprintln!("m4dx: capture to {path} failed: {e}"),
            },
            None => eprintln!("m4dx: capture readback failed"),
        }
    }

    /// Draws `back` into the layer's next drawable and presents it, in order on the queue. `on_queue_thread`:
    /// called by the queue's own thread (M4DX_PRESENT_ASYNC), which must not drain itself.
    pub(crate) fn present_now(&self, back: &Texture, sync_interval: u32, on_queue_thread: bool) -> Result<(), &'static str> {
        let Some(layer) = &self.layer else { return Ok(()) };
        let mut ps = self.present.lock().unwrap();
        // In D3D12's flip model, SyncInterval 0 doesn't tear: the newest frame is shown at the next vblank.
        // Tearing needs DXGI_PRESENT_ALLOW_TEARING, and dxgi reports that feature as unsupported. So the
        // layer stays display-synced; M4DX_ALLOW_TEARING=1 turns sync off for SyncInterval 0 (uncapped
        // benchmarks).
        let want_sync = sync_interval > 0 || !allow_tearing();
        if ps.display_sync != want_sync {
            layer.setDisplaySyncEnabled(want_sync);
            ps.display_sync = want_sync;
        }
        let drawable = {
            let _probe = crate::idle::scope(crate::idle::NEXT_DRAWABLE);
            crate::stats::timed(crate::stats::DRAWABLE_WAIT, || layer.nextDrawable()).ok_or("no drawable")?
        };
        let as_drawable: &ProtocolObject<dyn MTLDrawable> = ProtocolObject::from_ref(&*drawable);

        let q = &self.queue;
        let mut st = if on_queue_thread {
            q.lock_now()
        } else {
            crate::stats::timed(crate::stats::PRESENT_DRAIN, || q.drain());
            q.lock()
        };
        q.mtl.waitForDrawable(as_drawable);
        let cb = q.begin(&mut st).ok_or("no command buffer")?;
        let eyes = crate::stereo::eyes();
        if eyes == 2 && crate::stereo::mode() == crate::stereo::Mode::Reproject {
            self.present_reproject(&mut ps, &cb, &drawable.texture(), back)?;
        } else {
            self.present_pass(&ps, &cb, &drawable.texture(), back, eyes)?;
        }
        // M4DX_STEREO_COMPARE (sbs only): reproject's compose of this frame next to the real right eye.
        let compare = if eyes == 2 && crate::stereo_compare::frame().is_some() {
            let bufs = self.back_buffers.lock().unwrap().clone();
            crate::stereo_compare::encode(&self.queue.device, &cb, back, ps.drawable_format, &bufs)
        } else {
            None
        };
        let slot = ps.verify.as_mut().map(|v| {
            let slot = (v.next as usize) % VERIFY_SLOTS;
            v.next += 1;
            slot
        });
        if let (Some(slot), Some(v)) = (slot, ps.verify.as_ref()) {
            if let Some(ce) = cb.computeCommandEncoder() {
                full_barrier(ProtocolObject::from_ref(&*ce));
                let o = MTLOrigin { x: (back.width / 2) as _, y: (back.height / 2) as _, z: 0 };
                unsafe {
                    ce.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                        &back.mtl, 0, 0, o, MTLSize { width: 1, height: 1, depth: 1 }, &v.buf.mtl, (slot * 4) as _, 4, 4,
                    );
                }
                ce.endEncoding();
            }
        }
        if eyes == 2 {
            q.end_and_commit_span(&mut st, &cb, crate::stats::STEREO_PRESENT_GPU);
        } else {
            q.end_and_commit(&mut st, &cb);
        }
        q.mtl.signalDrawable(as_drawable);
        drawable.present();
        let (done, last) = q.timeline_values(&st);
        drop(st);
        if let Some(c) = compare {
            crate::stereo_compare::finish(c, last, || q.timeline_values(&q.lock_now()).0);
        }
        if let (Some(slot), Some(v)) = (slot, ps.verify.as_mut()) {
            v.pending.push_back((v.next, slot, last));
            v.poll(done);
            // Never more than the ring in flight.
            while v.pending.len() >= VERIFY_SLOTS - 8 {
                std::thread::yield_now();
                let d = q.timeline_values(&q.lock_now()).0;
                v.poll(d);
            }
        }
        crate::stereo::on_present(&self.back_buffers);
        Ok(())
    }

    /// M4DX_STEREO=reproject: both eyes from the frame that ends here (stereo_reproject.rs).
    #[cold]
    fn present_reproject(&self, ps: &mut PresentState, cb: &ProtocolObject<dyn MTL4CommandBuffer>, target: &ProtocolObject<dyn MTLTexture>, back: &Texture) -> Result<(), &'static str> {
        let bufs = self.back_buffers.lock().unwrap().clone();
        let cut = crate::stereo_cut::end_frame(&bufs);
        if ps.reproject.as_ref().is_none_or(|r| r.format() != ps.drawable_format) {
            match crate::stereo_reproject::Reproject::new(&self.queue.device, ps.drawable_format) {
                Ok(r) => ps.reproject = Some(r),
                Err(e) => {
                    eprintln!("m4dx: stereo reproject unavailable: {e}");
                    return self.present_pass(ps, cb, target, back, 2);
                }
            }
        }
        if ps.frame % 30 == 1 {
            if let Some(v) = &self.view {
                v.track_screen_rect();
            }
        }
        let cursor = crate::stereo_reproject::cursor(crate::macview::screen_rect(), target.width() as u32, target.height() as u32, back.width);
        ps.reproject.as_mut().unwrap().encode(cb, target, back, cut, cursor)
    }

    /// The present pass: `back` into the drawable (each eye's half with the SBS output on).
    fn present_pass(&self, ps: &PresentState, cb: &ProtocolObject<dyn MTL4CommandBuffer>, target: &ProtocolObject<dyn MTLTexture>, back: &Texture, eyes: u32) -> Result<(), &'static str> {
        let rp = MTL4RenderPassDescriptor::new();
        let att = unsafe { rp.colorAttachments().objectAtIndexedSubscript(0) };
        att.setTexture(Some(target));
        att.setLoadAction(MTLLoadAction::DontCare);
        att.setStoreAction(MTLStoreAction::Store);
        let enc = cb.renderCommandEncoderWithDescriptor(&rp).ok_or("no present encoder")?;
        full_barrier(ProtocolObject::from_ref(&*enc));
        enc.setRenderPipelineState(&ps.pipeline);
        unsafe { ps.table.setTexture_atIndex(back.mtl.gpuResourceID(), 0) };
        enc.setArgumentTable_atStages(&ps.table, MTLRenderStages::Fragment);
        if eyes == 1 {
            unsafe { enc.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3) };
        } else {
            // Stereo: the drawable is two eyes wide; each half gets the eye image (2D in both eyes until a
            // stereo mode makes the two differ).
            let (dw, dh) = (back.width as f64, back.height as f64);
            // M4DX_STEREO=sbs: the right half shows the back buffer's right-eye twin once it exists.
            let right = if crate::stereo_sbs::active() {
                crate::stereo_sbs::on_present();
                crate::stereo_sbs::twin_of(back)
            } else {
                None
            };
            for e in 0..eyes {
                if e == 1 {
                    if let Some(r) = &right {
                        unsafe { ps.table.setTexture_atIndex(r.mtl.gpuResourceID(), 0) };
                    }
                }
                enc.setViewport(MTLViewport { originX: e as f64 * dw, originY: 0.0, width: dw, height: dh, znear: 0.0, zfar: 1.0 });
                unsafe { enc.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3) };
            }
            if crate::stereo_sbs::active() {
                if ps.frame % 30 == 1 {
                    if let Some(v) = &self.view {
                        v.track_screen_rect();
                    }
                }
                crate::stereo_sbs::draw_cursor(&self.queue.device, &enc, ps.drawable_format, target.width() as u32, target.height() as u32, back.width);
            }
        }
        enc.endEncoding();
        Ok(())
    }
}

/// `M4DX_PRESENT_ASYNC=1`: in queue mode (`M4DX_ENCODE_ASYNC=queue`, the default), Present is queued on the
/// swapchain queue's thread like ExecuteCommandLists and Signal (drawable acquired there, just before the
/// present pass). Off by default. Read once.
pub fn present_async() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("M4DX_PRESENT_ASYNC").is_ok_and(|v| v.trim() == "1"))
}

impl Swapchain {
    /// ResizeBuffers: new back buffers and drawable size/format. The caller has drained the queue.
    pub fn resize(&self, w: u32, h: u32, dxgi_format: u32, count: u32) -> Result<Vec<Arc<Texture>>, &'static str> {
        let device = &self.queue.device;
        let bufs = make_back_buffers(device, w, h, dxgi_format, count)?;
        let dfmt = drawable_format(dxgi_format);
        let mut ps = self.present.lock().unwrap();
        let format_changed = ps.drawable_format != dfmt;
        if format_changed {
            ps.pipeline = Mtl(present_pipeline(device, dfmt)?);
            ps.drawable_format = dfmt;
            if let Some(layer) = &self.layer {
                layer.setPixelFormat(dfmt);
            }
        }
        if let Some(layer) = &self.layer {
            layer.setDrawableSize(CGSize { width: (w * crate::stereo::eyes()) as f64, height: h as f64 });
        }
        // M4DX_HDR (`touched` is never set without it): an HDR colour space whose drawable format is gone
        // (ResizeBuffers to 8-bit, or between RGB10A2 and RGBA16F) falls back to SDR, as dxgi.dll does; and the
        // layer's colorspace, set explicitly, survives setPixelFormat, so it is set again for the new format.
        if ps.hdr.touched && format_changed {
            if crate::hdr::needs_format(ps.hdr.color_space).is_some_and(|f| f != dfmt) {
                ps.hdr.color_space = crate::hdr::CS_G22_P709;
            }
            if let Some(layer) = &self.layer {
                crate::hdr::apply(layer, dfmt, &ps.hdr);
            }
        }
        *self.back_buffers.lock().unwrap() = bufs.clone();
        Ok(bufs)
    }

    /// M4DX_CALL_SWAPCHAIN_COLORSPACE (M4DX_HDR=1 only): SetColorSpace1 / SetHDRMetaData on the layer, and the
    /// layer read back. Holds the present lock, so it falls between two presents.
    pub fn colorspace(&self, p: &mut crate::wire::m4dx_swapchain_colorspace_params) -> Result<(), &'static str> {
        use crate::hdr;
        let mut ps = self.present.lock().unwrap();
        match p.op {
            crate::wire::M4DX_COLORSPACE_OP_QUERY => {}
            crate::wire::M4DX_COLORSPACE_OP_SET => {
                if !matches!(p.color_space, hdr::CS_G22_P709 | hdr::CS_G10_P709 | hdr::CS_G2084_P2020) {
                    return Err("unsupported colour space");
                }
                if hdr::needs_format(p.color_space).is_some_and(|f| f != ps.drawable_format) {
                    return Err("colour space does not match the back buffer format");
                }
                ps.hdr.color_space = p.color_space;
            }
            crate::wire::M4DX_COLORSPACE_OP_HDR10 => {
                ps.hdr.hdr10 = (p.has_hdr10 != 0).then(|| hdr::Hdr10 {
                    primaries: p.hdr10_primaries,
                    max_mastering: p.max_mastering,
                    min_mastering: p.min_mastering,
                    max_cll: p.max_cll,
                    max_fall: p.max_fall,
                });
            }
            _ => return Err("bad colour space op"),
        }
        if p.op != crate::wire::M4DX_COLORSPACE_OP_QUERY {
            ps.hdr.touched = true;
        }
        if let Some(layer) = &self.layer {
            if p.op != crate::wire::M4DX_COLORSPACE_OP_QUERY {
                hdr::apply(layer, ps.drawable_format, &ps.hdr);
            }
            let r = hdr::read_back(layer);
            p.pixel_format = r.pixel_format;
            p.wants_edr = r.wants_edr as u32;
            p.layer_cs = r.layer_cs;
            p.edr_metadata = r.edr_metadata;
        } else {
            p.pixel_format = ps.drawable_format.0 as u32;
            p.wants_edr = 0;
            p.layer_cs = crate::wire::M4DX_LAYER_CS_NONE;
            p.edr_metadata = 0;
        }
        p.color_space = ps.hdr.color_space;
        Ok(())
    }
}

fn make_back_buffers(device: &Arc<crate::device::Device>, w: u32, h: u32, dxgi_format: u32, count: u32) -> Result<Vec<Arc<Texture>>, &'static str> {
    // M4DX_STEREO=sbs: the back buffer is one eye, a camera size for the right eye's twins.
    if crate::stereo_sbs::enabled() {
        crate::stereo_sbs::set_eye(w, h);
    }
    (0..count)
        .map(|_| {
            Texture::create(device, w.max(1), h.max(1), dxgi_format, crate::wire::M4DX_TEXTURE_RENDER_TARGET, 1, 1)
                .map(Arc::new)
                .ok_or("back buffer format unsupported")
        })
        .collect()
}

fn present_pipeline(device: &crate::device::Device, dfmt: MTLPixelFormat) -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>, &'static str> {
    let lib = device
        .mtl
        .newLibraryWithSource_options_error(&NSString::from_str(PRESENT_MSL), None)
        .map_err(|_| "present shader compile failed")?;
    let pd = MTLRenderPipelineDescriptor::new();
    pd.setVertexFunction(lib.newFunctionWithName(&NSString::from_str("m4dx_present_vs")).as_deref());
    pd.setFragmentFunction(lib.newFunctionWithName(&NSString::from_str("m4dx_present_fs")).as_deref());
    unsafe { pd.colorAttachments().objectAtIndexedSubscript(0) }.setPixelFormat(dfmt);
    device.mtl.newRenderPipelineStateWithDescriptor_error(&pd).map_err(|_| "present pipeline failed")
}

impl Drop for Swapchain {
    fn drop(&mut self) {
        if self.layer.is_none() {
            return;
        }
        if let Some(v) = self.present.get_mut().unwrap().verify.as_mut() {
            let st = self.queue.lock_now();
            self.queue.wait_idle(&st);
            v.poll(self.queue.timeline_values(&st).0);
            eprintln!("m4dx: present-verify: {} presents checked, {} out of sequence", v.checked, v.bad);
        }
    }
}


/// M4DX_CAPTURE_FRAME=N writes the back buffer presented as frame N (1-based) to
/// M4DX_CAPTURE_PATH (a macOS path, BMP), for checking real apps without screenshots.
fn capture_frame() -> Option<u64> {
    static F: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *F.get_or_init(|| std::env::var("M4DX_CAPTURE_FRAME").ok().and_then(|v| v.parse().ok()))
}
