// SPDX-License-Identifier: LGPL-3.0-or-later
//! DXGI swapchain on a CAMetalLayer.
//!
//! Back buffers are our own textures (D3D12 back buffers are persistent resources, Metal
//! drawables are not). Present draws the back buffer into the next drawable with a tiny
//! full-screen pass, which also converts formats CAMetalLayer can't display (RGBA8).
//!
//! The CAMetalLayer and the view that shows it come from `macview` (CrossOver's `macdrv_functions`, or
//! AppKit on a winemac without them).
//!
//! Present queue (`M4DX_PRESENT_QUEUE`, on by default; `0` = the old path, everything on the app's queue and
//! thread): the display's pace never holds back the app's queue or the presenting thread. In the old path the
//! app's queue waited for the drawable (`waitForDrawable`) and the presenting thread for `nextDrawable`; with
//! display sync both wait for the display, so a frame slower than the refresh interval was held to the vblank
//! grid (a 13.7 ms frame at 16.7 ms on 120 Hz).
//!
//! Per present `n` the app's queue signals `ready` = n after the frame's work and Present returns; a present
//! thread of the swapchain's own waits (CPU, on the app queue's timeline) for that work, takes a drawable (`nextDrawable`: this is where the
//! display's back-pressure lands), and on the present queue (an MTL4CommandQueue of its own) waits for the
//! drawable, draws the back buffer into it, presents and signals `shown` = n. The app's queue waits only for
//! `shown` = n - (buffers - 1), before any work of the next frame: the frame that last used the back buffer the
//! app renders into next (DXGI rotates back buffers in order) must be drawn first. So rendering runs up to
//! buffers - 1 frames ahead of the display and never writes a back buffer the present queue may still read; when
//! it runs ahead, DXGI's frame-latency fence (signalled on the app's queue after Present) is held with it.
//! SyncInterval 0 is the flip-model "newest frame at the next vblank": the thread presents the newest frame
//! whose work has completed and drops older SyncInterval-0 frames still waiting (counted as `present_dropped`;
//! `shown` = n releases every older back buffer too). SyncInterval >= 1 frames are all presented, in order.
//! Display sync stays on (no tearing): every drawable reaches the display whole, at a vblank.
//! `ready` and `shown` are plain MTLEvents (GPU to GPU): no shared-event signal or wait on the app's queue, which cost
//! on Apple8 (M4DX_GPU_EVENT).
//!
//! Stereo (two eyes), M4DX_STEREO_COMPARE and frame capture keep presenting from the calling thread
//! (`present_inline`), on the present queue: the app's queue waits for `shown` = n - (buffers - 1), or = n for
//! reproject and compare, which read per-frame snapshot textures the next frame rewrites.
//! `M4DX_PRESENT_QUEUE=inline` uses that path for every swapchain (A/B: present queue without the thread).
//! `M4DX_PRESENT_QUEUE=early` keeps the thread, but it doesn't wait for the frame's work: it takes the drawable and commits
//! the present pass at once, and the present queue's wait for `ready` holds it back on the GPU, as in `inline`. A frame that
//! ends just before a vblank then doesn't depend on a thread waking up, taking a drawable and encoding in time. The drawable
//! is held while the frame renders. Metal 4 drops a GPU wait that lasts ~4 s, and would then show an unfinished picture, so
//! the thread commits early only once the frame before is done and the CPU has seen every Wait reached that this frame is behind
//! and that no GPU work is known to end (`may_commit`, `QueueState::frame_waits`): only the app's own signal ends such a Wait. A
//! Wait for another queue's Signal needs no look: that Signal comes with that queue's work, unless that queue is itself stuck in a
//! Wait only the CPU ends. With M4DX_WAIT_GATE (`auto`, the default) such a Wait is held on the queue's thread and nothing behind
//! it reaches the GPU. If the gate has to let one go (`Go::Ungated`: an app thread waits for that queue's thread), every present
//! goes the default way until that Wait is over (`gate::ungated_open`). With the gate on `0` or `owner`, `auto` is the default
//! way; `early` then has that hole.
//! The first present of a swapchain, and all while its queue has several, go the default way: their Waits aren't known.
//! `M4DX_PRESENT_QUEUE=auto`: `early` with the gate's proof. There is no way back while the display is behind (there was one until
//! 2026-12-28): it had nothing to protect. The present thread asks for its drawable once the frame before is done, so never later
//! than the default way does, and gets it no later. If none is free, it waits there until one is, and then takes the newest
//! frame that is done, as the default way does; only this thread waits, not the app. (`inline` is the path that makes the app wait.)
//! The old rule went by presents not committed yet: normal in a menu at 150-360 fps on 120 Hz, never seen in play at 50 fps, but what
//! the menu had set off lasted up to 4800 presents, 96 s of play (HZD, M2 Pro). And
//! the app's queue no longer waits for `shown` when the CPU already knows that present done (`PresentQueue::known_shown`):
//! that wait costs a shared-event signal and holds the next frame's first commit behind this frame's last one.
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
    /// M4DX_PRESENT_QUEUE (windowed swapchains): the present pass's own queue and events.
    pq: Option<PresentQueue>,
}

/// See the module comment.
struct PresentQueue {
    queue: Arc<Queue>,
    /// Signalled by the app's queue with the present number after the frame's work.
    ready: Mtl<ProtocolObject<dyn MTLEvent>>,
    /// Signalled by the present queue with the present number once the back buffer has been drawn (or skipped):
    /// every back buffer of that present and earlier is free.
    shown: Mtl<ProtocolObject<dyn MTLEvent>>,
    /// `queue`'s timeline as the CPU sees it.
    tl: Arc<crate::gpuevent::Timeline>,
    /// The app queue's timeline as the CPU sees it (the present thread waits for a frame's commits on it).
    main_tl: Arc<crate::gpuevent::Timeline>,
    /// Presents handed over so far (the `ready`/`shown` values); counted with the app queue's state locked.
    frames: std::sync::atomic::AtomicU64,
    /// The newest present the present thread has committed (or skipped): `PRESENT_BACKPRESSURE`.
    drawn: std::sync::atomic::AtomicU64,
    /// `Job::tl` of the newest present handed over; as `frames`.
    last_tl: std::sync::atomic::AtomicU64,
    /// `auto`: presents committed (or skipped) that the CPU hasn't seen done yet, with the present queue's timeline value that ends
    /// them, and the newest one it has.
    shown_at: Mutex<(std::collections::VecDeque<(u64, u64)>, u64)>,
    /// Present thread (None: `present_inline` from the caller's thread).
    mail: Option<Arc<Mailbox>>,
}

/// Frames waiting for the present thread.
#[derive(Default)]
struct Mailbox {
    st: Mutex<MailState>,
    cv: std::sync::Condvar,
}

#[derive(Default)]
struct MailState {
    jobs: std::collections::VecDeque<Job>,
    /// The thread is presenting a frame it took off `jobs`.
    busy: bool,
    started: bool,
    /// The swapchain is gone: the thread exits.
    stop: bool,
    thread: Option<std::thread::ThreadId>,
}

struct Job {
    n: u64,
    /// The app queue's timeline value of the frame's last commit.
    tl: u64,
    /// `early`: `tl` of the present before, and the Waits this frame is behind that only the app can end (None: not known).
    prev_tl: u64,
    waits: Option<Vec<crate::queue::SharedWait>>,
    back: Arc<Texture>,
    sync_interval: u32,
}

/// `early`: whether the present of a frame (its last commit: `tl`) can go to the GPU now: the frame is done, or the one before
/// it is (`prev_tl`) and every Wait in it is reached. Blocks up to `timeout_ms`. Looks again every few ms: commit feedback may be held back, and a
/// fence that was rewound after the GPU passed the Wait never shows the value again (then the frame's end counts).
fn may_commit(main: &crate::gpuevent::Timeline, tl: u64, prev_tl: u64, waits: &[crate::queue::SharedWait], timeout_ms: u64) -> bool {
    let end = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    let mut reached = 0;
    loop {
        if main.value() >= tl {
            return true;
        }
        let slept = if main.value() < prev_tl {
            main.wait(prev_tl, 2)
        } else if let Some((ev, v)) = waits.get(reached) {
            let r = ev.waitUntilSignaledValue_timeoutMS(*v, 2);
            reached += r as usize;
            r
        } else {
            return true;
        };
        if !slept && std::time::Instant::now() >= end {
            return false;
        }
    }
}

impl PresentQueue {
    fn create(main: &Queue, layer: &CAMetalLayer, threaded: bool) -> Option<PresentQueue> {
        let device = &main.device;
        let queue = Queue::create(device)?;
        queue.mtl.addResidencySet(&layer.residencySet());
        let tl = queue.timeline(&queue.lock_now());
        Some(PresentQueue {
            queue: Arc::new(queue),
            tl,
            ready: Mtl(device.mtl.newEvent()?),
            shown: Mtl(device.mtl.newEvent()?),
            main_tl: main.timeline(&main.lock_now()),
            frames: Default::default(),
            drawn: Default::default(),
            last_tl: Default::default(),
            shown_at: Default::default(),
            mail: threaded.then(Default::default),
        })
    }

    /// Present `n` ends with commit `tl` of the present queue (`auto`).
    fn note_shown(&self, n: u64, tl: u64) {
        self.shown_at.lock().unwrap().0.push_back((n, tl));
    }

    /// Whether the CPU knows that the present queue is done with present `n` and every one before it, so with their back buffers.
    fn known_shown(&self, n: u64, done: u64) -> bool {
        let mut g = self.shown_at.lock().unwrap();
        while g.0.front().is_some_and(|&(_, tl)| tl <= done) {
            g.1 = g.0.pop_front().map_or(g.1, |(k, _)| k);
        }
        g.1 >= n
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PresentMode {
    /// `M4DX_PRESENT_QUEUE=0`: the old path (app's queue, calling thread).
    Old,
    /// `inline`: the present queue, from the calling thread.
    Inline,
    /// Default: the present queue and thread.
    Thread,
    /// `early`: as `Thread`, but the present is committed before the frame's work has completed.
    Early,
    /// `auto`: `Early` resting on the wait gate's proof, else `Thread`, frame by frame (module comment).
    Auto,
}

/// `M4DX_PRESENT_QUEUE`: `0`, `inline`, `early`, `auto`, or anything else / unset = the present thread. Read once.
pub fn present_mode() -> PresentMode {
    static M: std::sync::OnceLock<PresentMode> = std::sync::OnceLock::new();
    *M.get_or_init(|| match std::env::var("M4DX_PRESENT_QUEUE").as_deref().map(str::trim) {
        Ok("0") => PresentMode::Old,
        Ok("inline") => PresentMode::Inline,
        Ok("early") => PresentMode::Early,
        // Without the gate a Wait for another queue's Signal proves nothing (module comment).
        Ok("auto") if crate::gate::proves() => PresentMode::Auto,
        _ => PresentMode::Thread,
    })
}

struct PresentState {
    pipeline: Mtl<ProtocolObject<dyn MTLRenderPipelineState>>,
    table: Mtl<ProtocolObject<dyn MTL4ArgumentTable>>,
    display_sync: bool,
    frame: u64,
    /// M4DX_PRESENT_TRACE=1: presented-handler statistics.
    trace: Option<crate::pacing::Trace>,
    /// Holds SyncInterval >= 1 to refresh / n when the display doesn't (pacing.rs; None: M4DX_PRESENT_PACE=0).
    pacer: Option<crate::pacing::Pacer>,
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
    /// The present thread may drop SyncInterval-0 frames: a present may skip frames, but never show an older one
    /// or the same one again.
    skip_ok: bool,
    skipped: u64,
}

const VERIFY_SLOTS: usize = 256;

fn present_verify() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("M4DX_PRESENT_VERIFY").is_ok_and(|v| v.trim() == "1"))
}

impl Verify {
    fn new(device: &Arc<crate::device::Device>, skip_ok: bool) -> Option<Verify> {
        let buf = crate::device::Buffer::create(device, (VERIFY_SLOTS * 4) as u64, crate::wire::M4DX_HEAP_READBACK)?;
        Some(Verify { buf, pending: Default::default(), next: 0, last: None, checked: 0, bad: 0, skip_ok, skipped: 0 })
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
                let ahead = val.wrapping_sub(prev) & 0xffff;
                if val != want && self.skip_ok && ahead > 1 && ahead < 0x8000 {
                    self.skipped += u64::from(ahead - 1);
                } else if val != want {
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
        layer.setMaximumDrawableCount(crate::pacing::drawable_count());
        layer.setDisplaySyncEnabled(true);
        view.layer_configured();
        // M4DX_LAYER_COMMIT=1 (opt-in): also flush on the macdrv path (pacing.rs).
        crate::pacing::commit();
        queue.mtl.addResidencySet(&layer.residencySet());

        let pq = if present_mode() != PresentMode::Old {
            // The thread presents mono frames only (module comment).
            let threaded = matches!(present_mode(), PresentMode::Thread | PresentMode::Early | PresentMode::Auto) && crate::stereo::eyes() == 1 && crate::stereo_compare::frame().is_none() && !crate::capture::on();
            let pq = PresentQueue::create(queue, &layer, threaded);
            if pq.is_none() {
                eprintln!("m4dx: present queue unavailable, presenting on the app's queue");
            }
            pq
        } else {
            None
        };

        let back_buffers = make_back_buffers(device, w, h, dxgi_format, count)?;
        let pipeline = present_pipeline(device, dfmt)?;
        let td = MTL4ArgumentTableDescriptor::new();
        td.setMaxTextureBindCount(1);
        let table = device.mtl.newArgumentTableWithDescriptor_error(&td).map_err(|_| "argument table failed")?;
        // The UI cut runs for the modes whose present ends its frame (stereo_cut::end_frame).
        if crate::stereo::eyes() == 2 && (crate::stereo::mode() == crate::stereo::Mode::Reproject || crate::stereo_compare::frame().is_some()) {
            crate::stereo_cut::set_queue(Arc::as_ptr(queue) as usize);
        }

        queue.count_swapchain(true);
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
                trace: crate::pacing::Trace::new(),
                pacer: crate::pacing::Pacer::new(),
                drawable_format: dfmt,
                verify: if present_verify() { Verify::new(device, pq.as_ref().is_some_and(|p| p.mail.is_some())) } else { None },
                reproject: None,
                hdr: Default::default(),
            }),
            pq,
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
        // Replays: the UI cut (and the near scan) run too; m4dx-replay calls stereo_cut::end_frame at present.
        if crate::stereo::eyes() == 2 && crate::stereo::mode() == crate::stereo::Mode::Reproject {
            crate::stereo_cut::set_queue(Arc::as_ptr(queue) as usize);
        }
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
                trace: None,
                pacer: None,
                drawable_format: dfmt,
                verify: None,
                reproject: None,
                hdr: Default::default(),
            }),
            pq: None,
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
    pub(crate) fn present_now(self: &Arc<Self>, back: &Arc<Texture>, sync_interval: u32, on_queue_thread: bool) -> Result<(), &'static str> {
        if let Some((pq, mail)) = self.pq.as_ref().and_then(|p| Some((p, p.mail.as_ref()?))) {
            return self.hand_over(pq, mail, back, sync_interval, on_queue_thread);
        }
        self.present_inline(back, sync_interval, on_queue_thread)
    }

    /// The present thread's part of Present on the calling thread (module comment): the app's queue signals
    /// `ready` and waits for the back buffer it renders into next, and the frame goes to the thread.
    fn hand_over(self: &Arc<Self>, pq: &PresentQueue, mail: &Arc<Mailbox>, back: &Arc<Texture>, sync_interval: u32, on_queue_thread: bool) -> Result<(), &'static str> {
        use std::sync::atomic::Ordering::Relaxed;
        let main = &self.queue;
        let mut st = if on_queue_thread {
            main.lock_now()
        } else {
            crate::stats::timed(crate::stats::PRESENT_DRAIN, || main.drain());
            main.lock()
        };
        let n = pq.frames.fetch_add(1, Relaxed) + 1;
        let tl = main.timeline_values(&st).1;
        let prev_tl = pq.last_tl.swap(tl, Relaxed);
        let auto = present_mode() == PresentMode::Auto;
        let waits = if auto || present_mode() == PresentMode::Early { Queue::take_frame_waits(&mut st).filter(|_| !crate::gate::ungated_open()) } else { None };
        main.mtl.signalEvent_value(&pq.ready, n);
        let lag = (self.back_buffers.lock().unwrap().len() as u64).saturating_sub(1);
        if n > lag {
            if !(auto && pq.known_shown(n - lag, pq.tl.value())) {
                main.wait_event_locked(&mut st, &pq.shown, n - lag);
            }
            // The present it waits for isn't even committed: the display is behind.
            if pq.drawn.load(Relaxed) < n - lag {
                crate::stats::count(crate::stats::PRESENT_BACKPRESSURE, 1);
            }
        }
        drop(st);
        let mut m = mail.st.lock().unwrap();
        m.jobs.push_back(Job { n, tl, prev_tl, waits, back: back.clone(), sync_interval });
        if !m.started {
            m.started = true;
            // SAFETY: a Swapchain is already used from any app thread and the queue's thread (its state is behind
            // mutexes); the Metal objects in it are thread-safe.
            struct SendRefs(std::sync::Weak<Swapchain>, Arc<Mailbox>);
            unsafe impl Send for SendRefs {}
            let refs = SendRefs(Arc::downgrade(self), mail.clone());
            if let Err(e) = std::thread::Builder::new().name("m4dx-present".into()).spawn(move || {
                let r = refs;
                present_thread(r.0, r.1)
            }) {
                eprintln!("m4dx: present thread: {e}");
                m.started = false;
                m.jobs.clear();
                drop(m);
                // Nothing will draw it: release the back buffer.
                pq.queue.mtl.signalEvent_value(&pq.shown, n);
                return Err("no present thread");
            }
        }
        drop(m);
        mail.cv.notify_all();
        crate::stereo::on_present(&self.back_buffers);
        Ok(())
    }

    /// The present thread's frame: the oldest waiting one, or for SyncInterval 0 the newest whose work has completed.
    /// Returns the frame it presented (or skipped for want of a drawable).
    fn present_job(&self, pq: &PresentQueue, mail: &Mailbox) -> Option<InFlight> {
        let Some(layer) = &self.layer else { return None };
        // The oldest waiting frame's work must complete first (frames complete in order); `early` leaves that wait to the GPU when it
        // can't last (`may_commit`).
        let Some((first, first_tl, prev_tl, waits)) = mail.st.lock().unwrap().jobs.front_mut().map(|j| (j.n, j.tl, j.prev_tl, j.waits.take())) else { return None };
        if waits.is_none() && present_mode() == PresentMode::Auto {
            crate::stats::count(crate::stats::PRESENT_AUTO_LATE, 1);
        }
        let mut waited_ms = 0u64;
        while !match &waits { Some(w) => may_commit(&pq.main_tl, first_tl, prev_tl, w, 1000), None => pq.main_tl.wait(first_tl, 1000) } {
            waited_ms += 1000;
            if waited_ms == 3000 {
                crate::faultlog::stall(Arc::as_ptr(&self.queue) as u64, pq.main_tl.value(), first_tl);
            }
            if waited_ms % 10_000 == 0 {
                eprintln!("m4dx: present thread: frame {first} not rendered after {} s", waited_ms / 1000);
            }
        }
        let mut job = take_newest(pq, mail, None);
        // Pacing (pacing.rs) holds this thread, and through `shown` the app's queue, as the display would.
        let (paced_ms, t0) = {
            let mut ps = self.present.lock().unwrap();
            let si = job.as_ref().map_or(0, |j| j.sync_interval);
            let paced_ms = ps.pacer.as_mut().map_or(0.0, |p| p.pace(si) * 1000.0);
            (paced_ms, ps.trace.is_some().then(std::time::Instant::now))
        };
        let drawable = {
            let _probe = crate::idle::scope(crate::idle::NEXT_DRAWABLE);
            crate::stats::timed(crate::stats::DRAWABLE_WAIT, || {
                let mut ps = self.present.lock().unwrap();
                // In D3D12's flip model, SyncInterval 0 doesn't tear (present_inline). M4DX_ALLOW_TEARING=1: no sync.
                let want_sync = job.as_ref().is_none_or(|j| j.sync_interval > 0) || !allow_tearing();
                if ps.display_sync != want_sync {
                    layer.setDisplaySyncEnabled(want_sync);
                    crate::pacing::commit();
                    ps.display_sync = want_sync;
                }
                drop(ps);
                layer.nextDrawable()
            })
        };
        let wait_ms = t0.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0);
        // Frames that completed while the thread waited for the drawable replace a SyncInterval-0 frame.
        job = take_newest(pq, mail, job);
        let Some(job) = job else { return None };
        let flight = Some(InFlight { n: job.n, tl: job.tl, main_tl: pq.main_tl.clone(), queue: Arc::as_ptr(&self.queue) as u64 });
        let q = &pq.queue;
        let mut ps = self.present.lock().unwrap();
        let mut st = q.lock_now();
        let release = |st: &mut std::sync::MutexGuard<'_, crate::queue::QueueState>| {
            q.mtl.signalEvent_value(&pq.shown, job.n);
            if present_mode() == PresentMode::Auto {
                pq.note_shown(job.n, q.timeline_values(st).1);
            }
            pq.drawn.store(job.n, std::sync::atomic::Ordering::Relaxed);
        };
        let Some(drawable) = drawable else {
            // Window occluded or minimised (1 s timeout): the frame isn't shown.
            static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
                eprintln!("m4dx: present thread: no drawable");
            }
            release(&mut st);
            return flight;
        };
        let as_drawable: &ProtocolObject<dyn MTLDrawable> = ProtocolObject::from_ref(&*drawable);
        q.wait_event_locked(&mut st, &pq.ready, job.n);
        q.mtl.waitForDrawable(as_drawable);
        let Some(cb) = q.begin(&mut st) else {
            release(&mut st);
            return flight;
        };
        if let Err(e) = self.present_pass(&ps, &cb, &drawable.texture(), &job.back, 1) {
            eprintln!("m4dx: present thread: {e}");
            release(&mut st);
            return flight;
        }
        let slot = verify_encode(&mut ps, &cb, &job.back);
        if pq.main_tl.value() < job.tl {
            crate::stats::count(crate::stats::PRESENT_EARLY, 1);
        }
        q.end_and_commit_present(&mut st, &cb, None, Some((Arc::as_ptr(&self.queue) as usize, job.tl)));
        q.mtl.signalDrawable(as_drawable);
        if present_log() {
            log_presented(as_drawable);
        }
        if let Some(t) = ps.trace.as_mut() {
            t.on_present(layer, as_drawable, wait_ms, paced_ms);
        }
        drawable.present();
        release(&mut st);
        let (done, last) = q.timeline_values(&st);
        drop(st);
        verify_after(&mut ps, slot, done, last, q);
        flight
    }

    /// Draws `back` into the layer's next drawable and presents it, from the calling thread: on the app's queue
    /// (M4DX_PRESENT_QUEUE=0), or on the present queue (module comment).
    fn present_inline(&self, back: &Texture, sync_interval: u32, on_queue_thread: bool) -> Result<(), &'static str> {
        let Some(layer) = &self.layer else { return Ok(()) };
        let mut ps = self.present.lock().unwrap();
        // In D3D12's flip model, SyncInterval 0 doesn't tear: the newest frame is shown at the next vblank.
        // Tearing needs DXGI_PRESENT_ALLOW_TEARING, and dxgi reports that feature as unsupported. So the
        // layer stays display-synced; M4DX_ALLOW_TEARING=1 turns sync off for SyncInterval 0 (uncapped
        // benchmarks).
        let want_sync = sync_interval > 0 || !allow_tearing();
        if ps.display_sync != want_sync {
            layer.setDisplaySyncEnabled(want_sync);
            crate::pacing::commit();
            ps.display_sync = want_sync;
        }
        let paced_ms = ps.pacer.as_mut().map_or(0.0, |p| p.pace(sync_interval) * 1000.0);
        let t0 = ps.trace.is_some().then(std::time::Instant::now);
        let drawable = {
            let _probe = crate::idle::scope(crate::idle::NEXT_DRAWABLE);
            crate::stats::timed(crate::stats::DRAWABLE_WAIT, || layer.nextDrawable()).ok_or("no drawable")?
        };
        let wait_ms = t0.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0);
        let as_drawable: &ProtocolObject<dyn MTLDrawable> = ProtocolObject::from_ref(&*drawable);

        let mut st = if on_queue_thread {
            self.queue.lock_now()
        } else {
            crate::stats::timed(crate::stats::PRESENT_DRAIN, || self.queue.drain());
            self.queue.lock()
        };
        let eyes = crate::stereo::eyes();
        // M4DX_PRESENT_QUEUE: hand the frame to the present queue (module comment); `q` is the queue the present
        // pass is committed on from here.
        let mut shown = None;
        let mut frame_end = None;
        let q = if let Some(pq) = &self.pq {
            let n = pq.frames.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            let main = &self.queue;
            frame_end = Some((Arc::as_ptr(main) as usize, main.timeline_values(&st).1));
            main.mtl.signalEvent_value(&pq.ready, n);
            let strict = eyes == 2 && (crate::stereo::mode() == crate::stereo::Mode::Reproject || crate::stereo_compare::frame().is_some());
            let lag = if strict { 0 } else { (self.back_buffers.lock().unwrap().len() as u64).saturating_sub(1) };
            if n > lag {
                main.wait_event_locked(&mut st, &pq.shown, n - lag);
            }
            drop(st);
            st = pq.queue.lock_now();
            pq.queue.wait_event_locked(&mut st, &pq.ready, n);
            shown = Some((&pq.shown, n));
            &pq.queue
        } else {
            &self.queue
        };
        // A present that fails from here still signals `shown`, or the app's queue would wait for it.
        let fail = |e: &'static str| {
            if let Some((ev, n)) = shown {
                q.mtl.signalEvent_value(ev, n);
            }
            Err(e)
        };
        q.order_across_wait(&mut st); // without a present queue `q` drew the frame the present pass reads
        q.mtl.waitForDrawable(as_drawable);
        let Some(cb) = q.begin(&mut st) else { return fail("no command buffer") };
        let r = if eyes == 2 && crate::stereo::mode() == crate::stereo::Mode::Reproject {
            self.present_reproject(&mut ps, &cb, &drawable.texture(), back)
        } else {
            self.present_pass(&ps, &cb, &drawable.texture(), back, eyes)
        };
        if let Err(e) = r {
            return fail(e);
        }
        // M4DX_STEREO_COMPARE (sbs only): reproject's compose of this frame next to the real right eye.
        let compare = if eyes == 2 && crate::stereo_compare::frame().is_some() {
            let bufs = self.back_buffers.lock().unwrap().clone();
            crate::stereo_compare::encode(&q.device, &cb, back, ps.drawable_format, &bufs)
        } else {
            None
        };
        let slot = verify_encode(&mut ps, &cb, back);
        q.end_and_commit_present(&mut st, &cb, (eyes == 2).then_some(crate::stats::STEREO_PRESENT_GPU), frame_end);
        q.mtl.signalDrawable(as_drawable);
        if present_log() {
            log_presented(as_drawable);
        }
        if let Some(t) = ps.trace.as_mut() {
            t.on_present(layer, as_drawable, wait_ms, paced_ms);
        }
        drawable.present();
        if let Some((ev, n)) = shown {
            q.mtl.signalEvent_value(ev, n);
        }
        let (done, last) = q.timeline_values(&st);
        let tl = compare.is_some().then(|| q.timeline(&st));
        drop(st);
        if let (Some(c), Some(tl)) = (compare, tl) {
            crate::stereo_compare::finish(c, &tl, last);
        }
        verify_after(&mut ps, slot, done, last, q);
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
        crate::faultlog::pass(cb, &rp, crate::faultlog::Kind::Present);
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

/// M4DX_PRESENT_QUEUE: the swapchain's present thread (module comment). It holds the swapchain only while it
/// presents a frame, so the swapchain's last reference may go away here (then `Drop` runs on this thread).
fn present_thread(weak: std::sync::Weak<Swapchain>, mail: Arc<Mailbox>) {
    mail.st.lock().unwrap().thread = Some(std::thread::current().id());
    let mut in_flight = None;
    loop {
        let mut m = next_job(&mail, STALL, in_flight.take(), |f| {
            crate::faultlog::stall(f.queue, f.main_tl.value(), f.tl);
            eprintln!("m4dx: present thread: frame {} not rendered after {} s, and no Present since", f.n, STALL.as_secs());
        });
        if m.jobs.is_empty() {
            return;
        }
        m.busy = true;
        drop(m);
        let sc = weak.upgrade();
        if let Some(sc) = &sc {
            if let Some(pq) = &sc.pq {
                in_flight = objc2::rc::autoreleasepool(|_| crate::stats::timed(crate::stats::PRESENT_THREAD, || sc.present_job(pq, &mail)));
            }
        } else {
            mail.st.lock().unwrap().jobs.clear();
        }
        // The reference goes first: whoever waits for the thread to be idle may then drop the last one.
        drop(sc);
        mail.st.lock().unwrap().busy = false;
        mail.cv.notify_all();
    }
}

/// The frame of the present committed last. It may still be on the GPU: `early` and `auto` commit before it is done.
struct InFlight {
    n: u64,
    tl: u64,
    main_tl: Arc<crate::gpuevent::Timeline>,
    /// The app's queue, for the fault log.
    queue: u64,
}

/// A frame not done after this long is reported (`faultlog::stall`), as in `present_job`.
const STALL: std::time::Duration = std::time::Duration::from_secs(3);

/// Waits for the present thread's next frame, or for `stop`. If neither comes within `limit`, looks once whether the frame in flight is
/// done, and reports it if not: with no further Present nothing else would. One extra wake-up per pause of the app, none in play.
fn next_job(mail: &Mailbox, limit: std::time::Duration, mut in_flight: Option<InFlight>, hung: impl Fn(&InFlight)) -> std::sync::MutexGuard<'_, MailState> {
    let t = std::time::Instant::now();
    let mut m = mail.st.lock().unwrap();
    while m.jobs.is_empty() && !m.stop {
        let left = limit.saturating_sub(t.elapsed());
        if in_flight.is_none() {
            m = mail.cv.wait(m).unwrap();
        } else if !left.is_zero() {
            m = mail.cv.wait_timeout(m, left).unwrap().0;
        } else if let Some(f) = in_flight.take().filter(|f| f.main_tl.value() < f.tl) {
            // Without the lock: this writes a file, and the app hands frames over.
            drop(m);
            hung(&f);
            m = mail.st.lock().unwrap();
        }
    }
    m
}

/// The present thread's next frame: `cur` if it is set and not a SyncInterval-0 frame, else the newest frame from the
/// front of the queue on whose work has completed, as long as every frame passed over is SyncInterval 0 (dropped).
/// Takes the front frame when `cur` is None, completed or not.
fn take_newest(pq: &PresentQueue, mail: &Mailbox, mut cur: Option<Job>) -> Option<Job> {
    let mut m = mail.st.lock().unwrap();
    if cur.is_none() {
        cur = m.jobs.pop_front();
    }
    let done = pq.main_tl.value();
    while cur.as_ref().is_some_and(|c| c.sync_interval == 0) && m.jobs.front().is_some_and(|j| j.tl <= done && j.sync_interval == 0) {
        cur = m.jobs.pop_front();
        crate::stats::count(crate::stats::PRESENT_DROPPED, 1);
    }
    cur
}

/// M4DX_PRESENT_VERIFY: copies the back buffer's centre texel into the next ring slot, in the present command buffer.
fn verify_encode(ps: &mut PresentState, cb: &ProtocolObject<dyn MTL4CommandBuffer>, back: &Texture) -> Option<usize> {
    let v = ps.verify.as_mut()?;
    let slot = (v.next as usize) % VERIFY_SLOTS;
    v.next += 1;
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
    Some(slot)
}

/// M4DX_PRESENT_VERIFY: after the commit of the present (`last` on `q`'s timeline, which has passed `done`).
fn verify_after(ps: &mut PresentState, slot: Option<usize>, done: u64, last: u64, q: &Queue) {
    let (Some(slot), Some(v)) = (slot, ps.verify.as_mut()) else { return };
    v.pending.push_back((v.next, slot, last));
    v.poll(done);
    // Never more than the ring in flight.
    while v.pending.len() >= VERIFY_SLOTS - 8 {
        std::thread::yield_now();
        let d = q.timeline_values(&q.lock_now()).0;
        v.poll(d);
    }
}

/// `M4DX_PRESENT_LOG=1` (diagnostic): when each drawable reached the display (`presentedTime`), summarised on
/// stderr every 240 presents: display intervals and drawables never shown. Read once.
fn present_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("M4DX_PRESENT_LOG").is_ok_and(|v| v.trim() == "1"))
}

#[cold]
fn log_presented(d: &ProtocolObject<dyn MTLDrawable>) {
    // (last presentedTime, intervals in ms, drawables not shown)
    static LOG: Mutex<(f64, Vec<f64>, u32)> = Mutex::new((0.0, Vec::new(), 0));
    let block = block2::RcBlock::new(|d: std::ptr::NonNull<ProtocolObject<dyn MTLDrawable>>| {
        let t = unsafe { d.as_ref().presentedTime() };
        let mut g = LOG.lock().unwrap();
        if t <= 0.0 {
            g.2 += 1;
        } else {
            if g.0 > 0.0 {
                let ms = (t - g.0) * 1e3;
                g.1.push(ms);
            }
            g.0 = t;
        }
        if g.1.len() + g.2 as usize >= 240 {
            let mut v = std::mem::take(&mut g.1);
            let dropped = std::mem::take(&mut g.2);
            v.sort_by(|a, b| a.total_cmp(b));
            let pct = |p: f64| v.get(((v.len().max(1) - 1) as f64 * p).round() as usize).copied().unwrap_or(0.0);
            let mean = v.iter().sum::<f64>() / v.len().max(1) as f64;
            let near = |c: f64| v.iter().filter(|&&x| (x - c).abs() < 1.5).count();
            eprintln!(
                "m4dx: present log: {} shown, {dropped} not shown; display interval ms mean {mean:.2} p10 {:.2} median {:.2} p90 {:.2}; ~8.3 ms {}, ~16.7 ms {}, ~25 ms {}",
                v.len(), pct(0.1), pct(0.5), pct(0.9), near(8.33), near(16.67), near(25.0)
            );
        }
    });
    unsafe { d.addPresentedHandler(block2::RcBlock::as_ptr(&block)) };
}

impl Swapchain {
    /// Waits until the present queue (M4DX_PRESENT_QUEUE) has finished every present pass committed so far.
    /// The app's queue is the caller's business.
    pub fn wait_present_idle(&self) {
        if let Some(mail) = self.pq.as_ref().and_then(|p| p.mail.as_ref()) {
            let mut m = mail.st.lock().unwrap();
            // Not on the present thread itself (Drop of the swapchain's last reference there).
            if m.thread != Some(std::thread::current().id()) {
                while m.busy || !m.jobs.is_empty() {
                    m = mail.cv.wait(m).unwrap();
                }
            }
        }
        if let Some(pq) = &self.pq {
            let st = pq.queue.lock_now();
            if !pq.queue.wait_idle(&st) {
                eprintln!("m4dx: present queue didn't go idle within 5 s");
            }
        }
    }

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
            crate::pacing::commit();
            if crate::pacing::trace_on() {
                crate::pacing::report_props(layer, &format!("after ResizeBuffers({w}x{h})"), true);
            }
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
        self.queue.count_swapchain(false);
        // The present queue may still read back buffers and drawables.
        self.wait_present_idle();
        crate::stereo_compare::flush();
        if let Some(mail) = self.pq.as_ref().and_then(|p| p.mail.as_ref()) {
            mail.st.lock().unwrap().stop = true;
            mail.cv.notify_all();
        }
        // Frames still waiting (the last reference went away on the present thread) are never drawn: the app's queue
        // may wait for them.
        if let Some(pq) = &self.pq {
            pq.queue.mtl.signalEvent_value(&pq.shown, u64::MAX);
        }
        let q = self.pq.as_ref().map_or(&self.queue, |p| &p.queue);
        if let Some(v) = self.present.get_mut().unwrap().verify.as_mut() {
            let st = q.lock_now();
            q.wait_idle(&st);
            v.poll(q.timeline_values(&st).0);
            eprintln!("m4dx: present-verify: {} presents checked, {} out of sequence, {} frames dropped", v.checked, v.bad, v.skipped);
        }
    }
}


/// M4DX_CAPTURE_FRAME=N writes the back buffer presented as frame N (1-based) to
/// M4DX_CAPTURE_PATH (a macOS path, BMP), for checking real apps without screenshots.
fn capture_frame() -> Option<u64> {
    static F: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *F.get_or_init(|| std::env::var("M4DX_CAPTURE_FRAME").ok().and_then(|v| v.parse().ok()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpuevent::Timeline;

    fn event() -> Mtl<ProtocolObject<dyn MTLSharedEvent>> {
        Mtl(MTLCreateSystemDefaultDevice().unwrap().newSharedEvent().unwrap())
    }

    #[test]
    fn early_waits_for_the_frame_before_and_the_apps_waits() {
        let tl = Timeline::new(&event().0);
        let (a, b) = (event(), event());
        let waits = [(a.clone(), 5), (b.clone(), 1)];
        // Frame 2 (commits 2 and 3) after frame 1 (commit 1).
        assert!(!may_commit(&tl, 3, 1, &[], 10), "frame 1 isn't done");
        tl.complete(1);
        assert!(may_commit(&tl, 3, 1, &[], 10));
        assert!(!may_commit(&tl, 3, 1, &waits, 10));
        a.setSignaledValue(5);
        assert!(!may_commit(&tl, 3, 1, &waits, 10), "one Wait is still stuck");
        b.setSignaledValue(1);
        assert!(may_commit(&tl, 3, 1, &waits, 10));
    }

    /// The app stops presenting with a frame still on the GPU: reported once if it hangs, not if it is done by then, and not before
    /// the limit; the next frame is taken at once either way.
    #[test]
    fn a_hung_last_frame_is_reported_without_another_present() {
        let ms = std::time::Duration::from_millis;
        let run = |done: bool, limit| {
            let tl = Timeline::new(&event().0);
            if done {
                tl.complete(1);
            }
            let mail = Arc::new(Mailbox::default());
            let (m, t) = (mail.clone(), tl.clone());
            let th = std::thread::spawn(move || {
                let said = std::cell::Cell::new(0);
                let g = next_job(&m, limit, Some(InFlight { n: 1, tl: 1, main_tl: t, queue: 0 }), |_| said.set(said.get() + 1));
                assert!(g.stop);
                said.get()
            });
            std::thread::sleep(ms(300));
            mail.st.lock().unwrap().stop = true;
            mail.cv.notify_all();
            th.join().unwrap()
        };
        assert_eq!(run(false, ms(20)), 1, "hung: once, not once per limit");
        assert_eq!(run(true, ms(20)), 0, "done");
        assert_eq!(run(false, ms(60_000)), 0, "not yet due");
    }

    /// The present thread got its drawable late (the display is behind): a frame taken early makes way for the newest one that is done
    /// by then, as on the default way, never for one that isn't, and never if the app asked for every frame to be shown.
    #[test]
    fn a_frame_taken_early_makes_way_for_newer_done_ones() {
        let Some(dev) = crate::device::Device::create().map(Arc::new) else { return eprintln!("no Metal device") };
        let main = Queue::create(&dev).unwrap();
        let layer = CAMetalLayer::new();
        layer.setDevice(Some(&dev.mtl));
        let pq = PresentQueue::create(&main, &layer, true).unwrap();
        let back = Arc::new(Texture::create(&dev, 4, 4, 28, crate::wire::M4DX_TEXTURE_RENDER_TARGET, 1, 1).unwrap());
        let job = |n, sync_interval| Job { n, tl: n, prev_tl: n - 1, waits: Some(Vec::new()), back: back.clone(), sync_interval };
        let mail = Mailbox::default();
        let n = |j: &Option<Job>| j.as_ref().map(|j| j.n);
        mail.st.lock().unwrap().jobs.extend([job(1, 0), job(2, 0), job(3, 0), job(4, 0)]);
        let cur = take_newest(&pq, &mail, None);
        assert_eq!(n(&cur), Some(1), "not done yet: taken early");
        (1..=3).for_each(|v| pq.main_tl.complete(v));
        assert_eq!(n(&take_newest(&pq, &mail, cur)), Some(3));
        assert_eq!(mail.st.lock().unwrap().jobs.len(), 1, "4 isn't done");
        pq.main_tl.complete(4);
        assert_eq!(n(&take_newest(&pq, &mail, Some(job(3, 1)))), Some(3), "SyncInterval 1: shown");
    }

    /// Recorded for the early present: only Waits that no GPU work is known to end.
    #[test]
    fn frame_waits_are_the_ones_only_the_app_can_end() {
        let Some(dev) = crate::device::Device::create().map(Arc::new) else { return eprintln!("no Metal device") };
        let (q, other) = (Queue::create(&dev).unwrap(), Queue::create(&dev).unwrap());
        let id = |q: &Queue| q as *const Queue as usize;
        q.count_swapchain(true);
        let f: Vec<_> = (0..6).map(|_| crate::device::Fence::create(&dev, 0).unwrap()).collect();
        // 0: nothing signals it. 1: the other queue was asked for this value. 2: for a higher one (its Signal may stand behind
        // this Wait). 3: this queue itself was. 4: as 1, but the gate let it go without knowing. 5: reached.
        let _p = (f[1].gpu_promise(1, id(&other)), f[2].gpu_promise(2, id(&other)), f[3].gpu_promise(1, id(&q)), f[4].gpu_promise(1, id(&other)));
        f[5].cpu_signal(1);
        let mut st = q.lock_now();
        assert!(Queue::take_frame_waits(&mut st).is_none(), "the first present: Waits before it weren't recorded");
        let ev: Vec<_> = f.iter().map(|f| f.event()).collect();
        for i in 0..6 {
            q.wait_gpu_how(&mut st, &f[i], &ev[i], 1, i == 4);
        }
        let w = Queue::take_frame_waits(&mut st).unwrap();
        let got: Vec<bool> = ev.iter().map(|e| w.iter().any(|(g, _)| std::ptr::eq(&**g, &**e))).collect();
        assert_eq!(got, [true, false, true, true, true, false]);
        assert!(Queue::take_frame_waits(&mut st).unwrap().is_empty(), "each Wait belongs to one frame");
        drop(st);
        f.iter().for_each(|f| f.cpu_signal(1));
    }

    #[test]
    fn frame_waits_need_one_swapchain_and_end_with_it() {
        let Some(dev) = crate::device::Device::create().map(Arc::new) else { return eprintln!("no Metal device") };
        let q = Queue::create(&dev).unwrap();
        let f = crate::device::Fence::create(&dev, 0).unwrap();
        let take = || Queue::take_frame_waits(&mut q.lock_now()).map(|w| w.len());
        let wait = |v| q.wait_gpu(&mut q.lock_now(), &f, &f.event(), v);
        assert_eq!(take(), None, "no swapchain");
        q.count_swapchain(true);
        assert_eq!((take(), take()), (None, Some(0)));
        // A second swapchain: neither one's present knows the frame's Waits.
        q.count_swapchain(true);
        wait(1);
        assert_eq!((take(), take(), take()), (None, None, None));
        // One left: known from its next present on.
        q.count_swapchain(false);
        wait(2);
        assert_eq!(take(), None);
        wait(3);
        assert_eq!(take(), Some(1));
        // None left: nothing is recorded, or kept.
        q.count_swapchain(false);
        wait(4);
        assert_eq!(take(), None);
        q.count_swapchain(true);
        assert_eq!((take(), take()), (None, Some(0)));
        f.cpu_signal(4);
    }

    #[test]
    fn known_shown_needs_the_presents_own_commit_done() {
        let Some(dev) = crate::device::Device::create() else { return };
        let dev = Arc::new(dev);
        let main = Queue::create(&dev).unwrap();
        let layer = CAMetalLayer::new();
        layer.setDevice(Some(&dev.mtl));
        let pq = PresentQueue::create(&main, &layer, true).unwrap();
        assert!(!pq.known_shown(1, 0));
        pq.note_shown(1, 1);
        pq.note_shown(2, 1); // skipped: no commit of its own
        pq.note_shown(3, 2);
        assert!(!pq.known_shown(1, 0));
        assert!(pq.known_shown(1, 1) && pq.known_shown(2, 1));
        assert!(!pq.known_shown(3, 1));
        assert!(pq.known_shown(3, 5) && pq.known_shown(2, 0));
    }

    /// The app rewound the fence after the GPU had passed the Wait: the frame's end ends the wait.
    #[test]
    fn early_doesnt_hang_on_a_rewound_fence() {
        let tl = Timeline::new(&event().0);
        let waits = [(event(), 5)];
        let t = tl.clone();
        let th = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            t.complete(1);
            t.complete(2);
        });
        assert!(may_commit(&tl, 2, 1, &waits, 3000));
        th.join().unwrap();
    }
}
