// SPDX-License-Identifier: LGPL-3.0-or-later
//! DXGI swapchain on a CAMetalLayer.
//!
//! Back buffers are our own textures (D3D12 back buffers are persistent resources, Metal
//! drawables are not). Present draws the back buffer into the next drawable with a tiny
//! full-screen pass, which also converts formats CAMetalLayer can't display (RGBA8).
//!
//! The CAMetalLayer comes from the Wine mac driver of CrossOver/Wine 11, which exports
//! `macdrv_functions` (layout as used by DXMT, src/winemetal/unix/winemetal_unix.c,
//! LGPL-2.1-or-later, Copyright (c) 2023-2026 Feifan He for CodeWeavers).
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

#[repr(C)]
struct MacdrvWinData {
    hwnd: *mut c_void,
    cocoa_window: *mut c_void,
    cocoa_view: *mut c_void,
    client_cocoa_view: *mut c_void,
}

#[repr(C)]
struct MacdrvFunctions {
    init_display_devices: Option<unsafe extern "C" fn(i32)>,
    get_win_data: Option<unsafe extern "C" fn(*mut c_void) -> *mut MacdrvWinData>,
    release_win_data: Option<unsafe extern "C" fn(*mut MacdrvWinData)>,
    get_cocoa_window: Option<unsafe extern "C" fn(*mut c_void, i32) -> *mut c_void>,
    create_metal_device: Option<unsafe extern "C" fn() -> *mut c_void>,
    release_metal_device: Option<unsafe extern "C" fn(*mut c_void)>,
    view_create_metal_view: Option<unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void>,
    view_get_metal_layer: Option<unsafe extern "C" fn(*mut c_void) -> *mut c_void>,
    view_release_metal_view: Option<unsafe extern "C" fn(*mut c_void)>,
    on_main_thread: Option<unsafe extern "C" fn(*mut c_void)>,
}

unsafe extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const std::ffi::c_char) -> *mut c_void;
}
const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;

unsafe extern "C" {
    static _dispatch_main_q: u8;
    fn dispatch_async_f(queue: *mut c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
}

/// Main thread: size the Metal view to its superview (Wine's client view) and let it follow resizes.
/// If the window fills its screen, cover the whole window instead: games that go "borderless" by making
/// a captioned window larger than the screen (frame off-screen, HZD) get clamped to the screen by macOS,
/// and the frame would show as a white margin around the client area.
extern "C" fn fill_superview(view: *mut c_void) {
    use objc2::msg_send;
    use objc2::runtime::AnyObject;
    use objc2_core_foundation::CGRect;
    unsafe {
        let view = view as *mut AnyObject;
        let sup: *mut AnyObject = msg_send![view, superview];
        if sup.is_null() {
            return;
        }
        let mut target: CGRect = msg_send![sup, bounds];
        let win: *mut AnyObject = msg_send![view, window];
        if !win.is_null() {
            let wf: CGRect = msg_send![win, frame];
            let screen: *mut AnyObject = msg_send![win, screen];
            let content: *mut AnyObject = msg_send![win, contentView];
            if !screen.is_null() && !content.is_null() {
                let sf: CGRect = msg_send![screen, frame];
                let fills = (wf.size.width - sf.size.width).abs() < 1.0 && (wf.size.height - sf.size.height).abs() < 1.0;
                if fills {
                    let cb: CGRect = msg_send![content, bounds];
                    target = msg_send![sup, convertRect: cb, fromView: content];
                }
            }
        }
        let old: CGRect = msg_send![view, frame];
        if std::env::var_os("M4DX_TRACE_VIEW").is_some() {
            eprintln!("m4dx: metal view {:?} -> {:?}", old, target);
        }
        if old != target {
            let _: () = msg_send![view, setFrame: target];
        }
        let _: () = msg_send![view, setAutoresizingMask: 18usize]; // NSViewWidthSizable | NSViewHeightSizable
    }
}

fn macdrv() -> Option<&'static MacdrvFunctions> {
    let p = unsafe { dlsym(RTLD_DEFAULT, c"macdrv_functions".as_ptr()) };
    unsafe { (p as *const MacdrvFunctions).as_ref() }
}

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
    metal_view: usize,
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
        let f = macdrv().ok_or("macdrv_functions not found (needs CrossOver/Wine 11 winemac)")?;
        let (get, rel, create_view, get_layer) = (
            f.get_win_data.ok_or("no get_win_data")?,
            f.release_win_data.ok_or("no release_win_data")?,
            f.view_create_metal_view.ok_or("no view_create_metal_view")?,
            f.view_get_metal_layer.ok_or("no view_get_metal_layer")?,
        );
        let (view, layer_ptr) = unsafe {
            let data = get(hwnd as usize as *mut c_void);
            if data.is_null() {
                return Err("no mac window data for HWND");
            }
            let view = create_view((*data).client_cocoa_view, Retained::as_ptr(&device.mtl.0) as *mut c_void);
            rel(data);
            if view.is_null() {
                return Err("macdrv_view_create_metal_view failed");
            }
            // AppKit only on the main thread: keep the Metal view covering the client view. Games that turn
            // a captioned window borderless after creating the swapchain (HZD) otherwise show the old
            // client area with a white margin around it.
            dispatch_async_f(&raw const _dispatch_main_q as *mut c_void, view, fill_superview);
            (view, get_layer(view))
        };
        let layer: Retained<CAMetalLayer> =
            unsafe { Retained::retain(layer_ptr as *mut CAMetalLayer) }.ok_or("no CAMetalLayer")?;
        let dfmt = drawable_format(dxgi_format);
        layer.setDevice(Some(&device.mtl));
        layer.setPixelFormat(dfmt);
        layer.setFramebufferOnly(true);
        layer.setDrawableSize(CGSize { width: w as f64, height: h as f64 });
        layer.setMaximumDrawableCount(3);
        layer.setDisplaySyncEnabled(true);
        queue.mtl.addResidencySet(&layer.residencySet());

        let back_buffers = make_back_buffers(device, w, h, dxgi_format, count)?;
        let pipeline = present_pipeline(device, dfmt)?;
        let td = MTL4ArgumentTableDescriptor::new();
        td.setMaxTextureBindCount(1);
        let table = device.mtl.newArgumentTableWithDescriptor_error(&td).map_err(|_| "argument table failed")?;

        Ok(Swapchain {
            queue: queue.clone(),
            back_buffers: Mutex::new(back_buffers),
            layer: Some(Mtl(layer)),
            metal_view: view as usize,
            present: Mutex::new(PresentState {
                pipeline: Mtl(pipeline),
                table: Mtl(table),
                display_sync: true,
                frame: 0,
                drawable_format: dfmt,
                verify: if present_verify() { Verify::new(device) } else { None },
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
            metal_view: 0,
            present: Mutex::new(PresentState { pipeline: Mtl(pipeline), table: Mtl(table), display_sync: true, frame: 0, drawable_format: dfmt, verify: None }),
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
            unsafe { dispatch_async_f(&raw const _dispatch_main_q as *mut c_void, self.metal_view as *mut c_void, fill_superview) };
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
        let rp = MTL4RenderPassDescriptor::new();
        let att = unsafe { rp.colorAttachments().objectAtIndexedSubscript(0) };
        att.setTexture(Some(&drawable.texture()));
        att.setLoadAction(MTLLoadAction::DontCare);
        att.setStoreAction(MTLStoreAction::Store);
        let enc = cb.renderCommandEncoderWithDescriptor(&rp).ok_or("no present encoder")?;
        full_barrier(ProtocolObject::from_ref(&*enc));
        enc.setRenderPipelineState(&ps.pipeline);
        unsafe { ps.table.setTexture_atIndex(back.mtl.gpuResourceID(), 0) };
        enc.setArgumentTable_atStages(&ps.table, MTLRenderStages::Fragment);
        unsafe { enc.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3) };
        enc.endEncoding();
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
        q.end_and_commit(&mut st, &cb);
        q.mtl.signalDrawable(as_drawable);
        drawable.present();
        let (done, last) = q.timeline_values(&st);
        drop(st);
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
        if ps.drawable_format != dfmt {
            ps.pipeline = Mtl(present_pipeline(device, dfmt)?);
            ps.drawable_format = dfmt;
            if let Some(layer) = &self.layer {
                layer.setPixelFormat(dfmt);
            }
        }
        if let Some(layer) = &self.layer {
            layer.setDrawableSize(CGSize { width: w as f64, height: h as f64 });
        }
        *self.back_buffers.lock().unwrap() = bufs.clone();
        Ok(bufs)
    }
}

fn make_back_buffers(device: &Arc<crate::device::Device>, w: u32, h: u32, dxgi_format: u32, count: u32) -> Result<Vec<Arc<Texture>>, &'static str> {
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
        if let Some(rel) = macdrv().and_then(|f| f.view_release_metal_view) {
            unsafe { rel(self.metal_view as *mut c_void) };
        }
    }
}


/// M4DX_CAPTURE_FRAME=N writes the back buffer presented as frame N (1-based) to
/// M4DX_CAPTURE_PATH (a macOS path, BMP), for checking real apps without screenshots.
fn capture_frame() -> Option<u64> {
    static F: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *F.get_or_init(|| std::env::var("M4DX_CAPTURE_FRAME").ok().and_then(|v| v.parse().ok()))
}
