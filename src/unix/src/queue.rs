// SPDX-License-Identifier: LGPL-3.0-or-later
//! ID3D12CommandQueue: turns recorded command streams into Metal 4 command buffers.
//!
//! P1 runs in "reference interpreter" mode (PLAN 3.7): one Metal encoder per recorded
//! operation, with a full queue barrier in front of each encoder. Correct but slow on
//! purpose; the planner (P5/P6) replaces this.
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard};

use objc2::Message;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::*;

use crate::device::{Buffer, Device, Mtl};
use crate::handles;
use crate::pipeline::{ComputePipeline, Pipeline, RootSig, VERTEX_BUFFER_BASE};
use crate::wire;

pub struct Queue {
    pub device: Arc<Device>,
    pub mtl: Mtl<ProtocolObject<dyn MTL4CommandQueue>>,
    /// Encoder for submit-time encoding (bindings: vertex buffers, top-level argument buffer). Used under the state lock.
    enc: Encoder,
    state: Mutex<QueueState>,
    /// M4DX_ENCODE_ASYNC=queue: operations waiting for this queue's submit thread.
    deferred: Arc<Deferred>,
    /// M4DX_IDLE_PROBE: this queue's number, last submitting app thread and submit thread.
    pub idle: crate::idle::QueueIds,
}

/// M4DX_ENCODE_ASYNC=queue: ExecuteCommandLists and Signal of one queue, run in order on the queue's own
/// thread (Wait drains it and runs on the caller's thread, lib.rs queue_wait). Each op carries an encode_pool ticket, so handles released after the call stay valid
/// until it ran.
#[derive(Default)]
pub struct Deferred {
    st: Mutex<DeferredState>,
    cv: std::sync::Condvar,
}

#[derive(Default)]
struct DeferredState {
    ops: std::collections::VecDeque<(DeferredOp, u64)>,
    /// The thread is running an op it took off `ops`.
    busy: bool,
    started: bool,
    /// App threads in `Queue::drain`, and since when there is one.
    drainers: (u32, Option<std::time::Instant>),
}

pub enum DeferredOp {
    /// The streams of one ExecuteCommandLists call (copied: the app may reset its lists right away).
    Submit(Vec<Vec<u8>>),
    /// With M4DX_GPU_EVENT, the fence's GPU event the call promised the signal on (Fence::gpu_promise).
    Signal(Arc<crate::device::Fence>, u64, Option<Mtl<ProtocolObject<dyn MTLEvent>>>),
    /// M4DX_WAIT_GATE: ID3D12CommandQueue::Wait on the fence's event at the call, held on the queue's thread
    /// until the GPU can get past it (crate::gate), then encoded.
    Wait(Arc<crate::device::Fence>, Mtl<ProtocolObject<dyn MTLSharedEvent>>, u64),
    /// M4DX_PRESENT_ASYNC=1: IDXGISwapChain::Present of this back buffer with this sync interval.
    Present(Arc<crate::swapchain::Swapchain>, Arc<crate::device::Texture>, u32),
}

// SAFETY: fences and streams are only used by the queue's thread once queued.
unsafe impl Send for DeferredOp {}

/// A Wait for a shared event to reach a value.
pub(crate) type SharedWait = (Mtl<ProtocolObject<dyn MTLSharedEvent>>, u64);

pub struct QueueState {
    /// GPU timeline of this queue: value N is signalled after the Nth commit completes.
    timeline: Mtl<ProtocolObject<dyn MTLSharedEvent>>,
    /// The timeline as the CPU sees it (`timeline` itself, or with M4DX_GPU_EVENT the commit feedback handlers).
    tl: Arc<crate::gpuevent::Timeline>,
    /// A queue Wait was encoded after the last commit.
    waited: bool,
    /// `M4DX_PRESENT_QUEUE=early`, `auto`: the app's Waits since the last Present that no GPU work was known to end when they were
    /// encoded (`Fence::wait_ends_on_gpu`): only those can be stuck until the app signals. None: not recorded.
    frame_waits: Option<Vec<SharedWait>>,
    /// Swapchains with a window that present on this queue.
    swapchains: u32,
    /// The next commit waits for `timeline` to reach this too (`Queue::order_across_wait`); 0: nothing to wait for.
    own_wait: u64,
    /// M4DX_GPU_EVENT: the last value `timeline` was signalled with (only for Signals that signal a fence's shared event).
    tl_signalled: u64,
    next_value: u64,
    /// The last batch of new-texture clears this queue's commits wait for (texinit.rs).
    texinit: u64,
    /// next_value as the device sees it, for deferred resource release (Device::release_after_gpu).
    submitted: Arc<std::sync::atomic::AtomicU64>,
    /// Command allocators with the timeline value after which they can be reset.
    allocators: Vec<(Mtl<ProtocolObject<dyn MTL4CommandAllocator>>, u64)>,
    /// Per-draw data written by the CPU (top-level argument buffers).
    upload: UploadRing,
    /// Encode contexts for parallel submit-time encoding, with the timeline value after which each is free.
    ctxs: Vec<(EncodeContext, u64)>,
    /// Lists encoded at Close that were committed, kept alive until the GPU passed the value.
    inflight: Vec<(Arc<Encoded>, u64)>,
    /// M4DX_QUEUE_THREADS: the state the chunk of a call starting at a list began with last time a
    /// call with as many lists was cut there, keyed by (lists, first list): a helper thread encodes the
    /// chunk from it (`ChunkIn`), and the chunk is committed only if the actual state matches. With M4DX_TUNE=1
    /// only the cuts where it usually does go to a helper (tune.rs).
    chunk_hist: crate::tune::Cuts<ChunkIn>,
    /// Cuts (as in `chunk_hist`) whose chunk had an upscale the last time: a helper would hand it back (`Sink::keeps`), so it gets none.
    upscale_cuts: std::collections::HashSet<crate::tune::Cut>,
    /// M4DX_WAIT_CHECK=1: an event this queue signals right after each Wait, and its last value (`wait_check`).
    wait_probe: Option<(Mtl<ProtocolObject<dyn MTLSharedEvent>>, u64)>,
    /// Fence events this queue encoded a Wait or Signal on, kept alive until the GPU is past the operation (`hold`).
    held: Vec<Held>,
}

/// A fence's shared event that a queue Wait or Signal encoded on this queue refers to. Metal 4 doesn't keep an
/// `MTLSharedEvent` alive for queue operations still pending on it (it does a non-shared `MTLEvent`: retainCount
/// probe, M5 Max, macOS 27.2.1), and D3D12 lets the app release a fence right after ID3D12CommandQueue::Wait/Signal:
/// freed under a pending `waitForEvent`, the event let the wait through at once (native Metal probe, M5 Max).
struct Held {
    ev: Mtl<ProtocolObject<dyn MTLSharedEvent>>,
    /// The first commit after the operation: a Wait has been satisfied once the timeline passed it.
    retire: u64,
    /// A Signal's value: it has run once the event has it too (commits may complete out of order).
    signal: Option<u64>,
}

/// An NSError and the errors under it, on one line: domain, code, description and the other userInfo values
/// (NSError's Debug prints nested errors as bare pointers).
fn nserror_text(e: &objc2_foundation::NSError, depth: usize) -> String {
    let mut s = format!("{} {} \"{}\"", e.domain(), e.code(), e.localizedDescription());
    let info = e.userInfo();
    for k in info.allKeys().iter() {
        let name = k.to_string();
        if name.starts_with("NSUnderlying") || name.starts_with("NSMultipleUnderlying") || name == "NSLocalizedDescription" {
            continue;
        }
        if let Some(v) = info.objectForKey(&k) {
            s += &format!(", {name}={}", format!("{v:?}").replace('\n', " "));
        }
    }
    if depth < 4 {
        for u in e.underlyingErrors().iter() {
            s += &format!(" <- [{}]", nserror_text(&u, depth + 1));
        }
    }
    s
}

/// A queue the app releases while its work runs. The test moves the timeline itself: no GPU work.
#[cfg(test)]
mod release_tests {
    use super::*;
    use crate::handles::{Object, into_handle, release};

    #[test]
    fn a_released_queue_outlives_its_work() {
        let device = Arc::new(Device::create().expect("Metal device"));
        let q = Arc::new(Queue::create(&device).expect("queue"));
        let alive = Arc::downgrade(&q);
        let tl = {
            let st = q.lock();
            st.submitted.store(1, std::sync::atomic::Ordering::Release); // one commit, not finished
            q.timeline(&st)
        };
        unsafe { release(into_handle(Object::Queue(q))) };
        assert!(alive.upgrade().is_some(), "freed with work still running");
        device.reap_released();
        assert!(alive.upgrade().is_some(), "freed by the next submit with work still running");
        tl.complete(1);
        device.reap_released();
        assert!(alive.upgrade().is_none(), "kept after its work finished");

        // With nothing running it goes at once.
        let q = Arc::new(Queue::create(&device).expect("queue"));
        let alive = Arc::downgrade(&q);
        unsafe { release(into_handle(Object::Queue(q))) };
        assert!(alive.upgrade().is_none(), "an idle queue is kept");
    }

    /// Memory of the app's under a heap whose buffer it released while a queue works: in use until that work is done.
    #[test]
    fn host_memory_is_in_use_until_the_gpu_is_done() {
        let device = Arc::new(Device::create().expect("Metal device"));
        const SIZE: usize = 1 << 16;
        let layout = std::alloc::Layout::from_size_align(SIZE, 1 << 14).unwrap();
        let mem = unsafe { std::alloc::alloc_zeroed(layout) };
        let used = || crate::device::host_memory_in_use(Some(&device), mem as u64);
        let q = Arc::new(Queue::create(&device).expect("queue"));
        let tl = {
            let st = q.lock();
            st.submitted.store(1, std::sync::atomic::Ordering::Release); // one commit, not finished
            q.timeline(&st)
        };
        assert!(!used());
        let heap = Arc::new(crate::device::Heap::create_host(&device, mem as u64, SIZE as u64, wire::M4DX_HEAP_READBACK).expect("heap"));
        let buffer = Arc::new(Buffer::create_placed(&heap, SIZE as u64, 0).expect("buffer"));
        unsafe { release(into_handle(Object::Buffer(buffer))) };
        unsafe { release(into_handle(Object::Heap(heap))) };
        assert!(used(), "free with work still running");
        tl.complete(1);
        assert!(!used(), "in use after the work finished");
        unsafe { std::alloc::dealloc(mem, layout) };
    }
}

#[cfg(test)]
mod nserror_tests {
    use objc2_foundation::{NSDictionary, NSError, NSString, NSUnderlyingErrorKey};

    #[test]
    fn prints_the_errors_underneath() {
        let inner = NSError::new(5, &NSString::from_str("InnerDomain"));
        let info = NSDictionary::from_slices(&[unsafe { NSUnderlyingErrorKey }], &[&*inner as &objc2::runtime::AnyObject]);
        let outer = unsafe { NSError::errorWithDomain_code_userInfo(&NSString::from_str("OuterDomain"), 1, Some(&info)) };
        let t = super::nserror_text(&outer, 0);
        assert!(t.starts_with("OuterDomain 1 ") && t.contains(" <- [InnerDomain 5 "), "{t}");
    }
}

/// Commits after which a held Signal is let go even if its event never got the value (a GPU error dropped it).
const HELD_SLACK: u64 = 64;

const UPLOAD_CHUNK: u64 = 1 << 20;

/// Frame replay (tools/replay): called on completion of every commit with (COMMIT_TAG at commit time, GPU start,
/// GPU end in seconds, command buffers in the commit). Unset in the layer: one check per commit.
pub type CommitTimingHook = Box<dyn Fn(u64, f64, f64, usize) + Send + std::marker::Sync>;
pub static COMMIT_TIMING: std::sync::OnceLock<CommitTimingHook> = std::sync::OnceLock::new();
pub static COMMIT_TAG: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Frame replay (--cpu-only): commits carry an empty command buffer instead of the encoded ones, so everything but
/// the GPU work happens. Never set in a game.
pub static NULL_GPU: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Debug (M4DX_VERIFY_COPIES): a buffer-to-texture copy with a snapshot of its source bytes.
/// Blit option selecting one plane of a combined depth-stencil texture (none for other formats).
fn plane_option(t: &crate::device::Texture, plane: u32) -> MTLBlitOption {
    if t.mtl.pixelFormat() == MTLPixelFormat::Depth32Float_Stencil8 {
        if plane == 1 { MTLBlitOption::StencilFromDepthStencil } else { MTLBlitOption::DepthFromDepthStencil }
    } else {
        MTLBlitOption::None
    }
}

type VerifyEntry = (Arc<crate::device::Texture>, Vec<u8>, wire::m4dx_cmd_copy_buffer_to_texture);
/// Copies recorded in the current submit, checked once it completes.
static VERIFY: Mutex<Vec<VerifyEntry>> = Mutex::new(Vec::new());
/// Every copy seen so far, checked again by recheck_copies (at the capture frame).
static VERIFIED: Mutex<Vec<VerifyEntry>> = Mutex::new(Vec::new());

fn verify_copy(t: &crate::device::Texture, src: &[u8], c: &wire::m4dx_cmd_copy_buffer_to_texture, when: &str) -> usize {
    let (pitch, rows) = (c.row_pitch as usize, c.rows_per_image.max(1) as usize);
    let size = MTLSize { width: c.w as _, height: c.hgt.max(1) as _, depth: 1 };
    let Some(got) = t.device.debug_read_region(t, c.mip, c.slice, MTLOrigin { x: c.x as _, y: c.y as _, z: c.z as _ }, size, pitch, rows) else {
        eprintln!("m4dx: verify: readback failed");
        return 0;
    };
    // Compare only the bytes of each row the copy wrote, not the pitch padding.
    let row_bytes = match crate::formats::block_info(t.mtl.pixelFormat()) {
        Some((bw, bytes)) => (c.w as usize).div_ceil(bw as usize) * bytes as usize,
        None => pitch,
    }
    .min(pitch);
    let bad = (0..rows).filter(|r| got[r * pitch..r * pitch + row_bytes] != src[r * pitch..r * pitch + row_bytes]).count();
    if bad > 0 || when == "copy" {
        eprintln!("m4dx: verify[{when}] tex={:p} {:?} mip={} {}x{}: {} of {} rows differ", t as *const _, t.mtl.pixelFormat(), c.mip, c.w, c.hgt, bad, rows);
    }
    bad
}

/// Re-reads every texture region copied so far and compares it with the uploaded bytes.
pub fn recheck_copies() {
    let list = VERIFIED.lock().unwrap();
    let bad = list.iter().filter(|(t, src, c)| verify_copy(t, src, c, "recheck") > 0).count();
    eprintln!("m4dx: recheck: {bad} of {} copied regions changed since upload", list.len());
}

/// Linear allocator over shared buffers, each reusable once the GPU passed its timeline value.
#[derive(Default)]
pub(crate) struct UploadRing {
    chunks: Vec<(Buffer, u64)>,
    cur: Option<usize>,
    off: u64,
    last_off: u64,
    /// Scratch buffers larger than a chunk, kept until the GPU passed their timeline value.
    big: Vec<(Buffer, u64)>,
    /// Transient textures (region resolves), resident until the GPU passed their timeline value.
    temps: Vec<(Retained<ProtocolObject<dyn MTLTexture>>, u64)>,
    /// MetalFX scalers in use, until the GPU passed their timeline value.
    scalers: Vec<(crate::upscale::InUse, u64)>,
}

impl UploadRing {
    /// Returns (cpu pointer, gpu address) of `size` fresh bytes. `retire` is the timeline value
    /// of the command buffer being recorded.
    fn alloc(&mut self, device: &Arc<Device>, size: u64, done: u64, retire: u64) -> Option<(*mut u8, u64)> {
        let size = size.next_multiple_of(256).max(256);
        if size > UPLOAD_CHUNK {
            return None;
        }
        if self.cur.is_none() || self.off + size > UPLOAD_CHUNK {
            let idx = match self.chunks.iter().position(|(_, r)| *r <= done) {
                Some(i) => i,
                None => {
                    crate::calls::n(crate::calls::K::UploadChunkNew, 1);
                    self.chunks.push((Buffer::create(device, UPLOAD_CHUNK, wire::M4DX_HEAP_UPLOAD)?, 0));
                    self.chunks.len() - 1
                }
            };
            self.cur = Some(idx);
            self.off = 0;
        }
        let i = self.cur.unwrap();
        let c = &mut self.chunks[i];
        c.1 = retire;
        let r = ((c.0.cpu_ptr + self.off) as *mut u8, c.0.gpu_va + self.off);
        self.last_off = self.off;
        self.off += size;
        Some(r)
    }

    /// As `alloc`, at an offset that keeps the allocation's end within `limit` bytes of its chunk's start:
    /// a fresh chunk when the current one is past that (the rest of the current one is left unused).
    fn alloc_below(&mut self, device: &Arc<Device>, size: u64, limit: u64, done: u64, retire: u64) -> Option<(*mut u8, u64)> {
        if self.cur.is_some() && self.off + size.next_multiple_of(256).max(256) > limit {
            self.off = UPLOAD_CHUNK; // makes `alloc` move to another chunk, at offset 0
        }
        self.alloc(device, size, done, retire)
    }

    /// Memory from before a split of the list (`Sink::split`) that the next command buffer still uses: its chunk,
    /// found by a GPU address in it, isn't reused before the GPU passed `retire`.
    fn hold(&mut self, gpu: u64, retire: u64) {
        if let Some(c) = self.chunks.iter_mut().find(|c| (c.0.gpu_va..c.0.gpu_va + UPLOAD_CHUNK).contains(&gpu)) {
            c.1 = c.1.max(retire);
        }
    }

    /// The chunk buffer and offset of the most recent allocation (for GPU copies out of it).
    fn last(&self) -> (Retained<ProtocolObject<dyn MTLBuffer>>, u64) {
        (self.chunks[self.cur.unwrap()].0.mtl.0.clone(), self.last_off)
    }

    /// Keeps a transient texture alive and resident for the command buffer being recorded.
    fn keep_texture(&mut self, device: &Arc<Device>, t: Retained<ProtocolObject<dyn MTLTexture>>, done: u64, retire: u64) {
        self.temps.retain(|(old, r)| {
            let keep = *r > done;
            if !keep {
                device.remove_resident(ProtocolObject::from_ref(&**old));
            }
            keep
        });
        crate::calls::n(crate::calls::K::TempTextureNew, 1);
        device.add_resident(ProtocolObject::from_ref(&*t));
        self.temps.push((t, retire));
    }

    /// CPU-visible scratch of any size: (cpu pointer, gpu address), valid for the command buffer
    /// being recorded.
    fn alloc_any(&mut self, device: &Arc<Device>, size: u64, done: u64, retire: u64) -> Option<(*mut u8, u64)> {
        if size <= UPLOAD_CHUNK {
            return self.alloc(device, size, done, retire);
        }
        self.big.retain(|(_, r)| *r > done);
        let b = Buffer::create(device, size.next_multiple_of(4096), wire::M4DX_HEAP_UPLOAD)?;
        let r = (b.cpu_ptr as *mut u8, b.gpu_va);
        self.big.push((b, retire));
        Some(r)
    }

    /// GPU scratch memory for staged copies: (buffer, offset), valid for the command buffer being recorded.
    fn scratch(&mut self, device: &Arc<Device>, size: u64, done: u64, retire: u64) -> Option<(Retained<ProtocolObject<dyn MTLBuffer>>, u64)> {
        if size <= UPLOAD_CHUNK {
            self.alloc(device, size, done, retire)?;
            return Some(self.last());
        }
        self.big.retain(|(_, r)| *r > done);
        crate::calls::n(crate::calls::K::ScratchBufferNew, 1);
        let b = Buffer::create(device, size.next_multiple_of(4096), wire::M4DX_HEAP_DEFAULT)?;
        let m = b.mtl.0.clone();
        self.big.push((b, retire));
        Some((m, 0))
    }
}

/// Bytes per texel of one plane of a texture, for staging copies through a buffer.
fn plane_bpp(t: &crate::device::Texture, plane: u32) -> Option<usize> {
    let f = t.mtl.pixelFormat();
    Some(match f {
        MTLPixelFormat::Depth32Float_Stencil8 => if plane == 1 { 1 } else { 4 },
        MTLPixelFormat::Depth32Float => 4,
        MTLPixelFormat::Depth16Unorm => 2,
        MTLPixelFormat::Stencil8 | MTLPixelFormat::X32_Stencil8 => 1,
        _ => crate::formats::bytes_per_element(f)? as usize,
    })
}

impl Queue {
    pub fn create(device: &Arc<Device>) -> Option<Queue> {
        let mtl = device.mtl.newMTL4CommandQueue()?;
        mtl.addResidencySet(&device.residency);
        let timeline = crate::evcount::shared_event(&device.mtl)?;
        let tl = crate::gpuevent::Timeline::new(&timeline);
        let submitted = device.register_timeline(&tl);
        Some(Queue {
            device: device.clone(),
            mtl: Mtl(mtl),
            enc: Encoder::create(device)?,
            deferred: Arc::new(Deferred::default()),
            idle: Default::default(),
            state: Mutex::new(QueueState { timeline: Mtl(timeline), tl, waited: false, frame_waits: None, swapchains: 0, own_wait: 0, tl_signalled: 0, next_value: 0, texinit: 0, submitted, allocators: Vec::new(), upload: UploadRing::default(), ctxs: Vec::new(), inflight: Vec::new(), upscale_cuts: Default::default(), chunk_hist: crate::tune::Cuts::new(crate::tune::on()), wait_probe: None, held: Vec::new() }),
        })
    }

    /// The queue state, after every queued ExecuteCommandLists/Signal/Wait has run (M4DX_ENCODE_ASYNC=queue).
    pub fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.drain();
        self.lock_now()
    }

    pub(crate) fn lock_now(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap()
    }

    /// M4DX_ENCODE_ASYNC=queue: waits until this queue's thread has run everything queued so far.
    pub fn drain(&self) {
        let d = &self.deferred;
        let mut st = d.st.lock().unwrap_or_else(|e| e.into_inner());
        if !st.started {
            return;
        }
        let t = std::time::Instant::now();
        let mut waited = false;
        let _probe = (st.busy || !st.ops.is_empty()).then(|| crate::idle::scope(crate::idle::DRAIN));
        while st.busy || !st.ops.is_empty() {
            if !waited {
                waited = true;
                st.drainers.0 += 1;
                st.drainers.1.get_or_insert(t);
                crate::device::gate_wake(); // a held Wait sees the drainer
            }
            st = d.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        if waited {
            st.drainers.0 -= 1;
            if st.drainers.0 == 0 {
                st.drainers.1 = None;
            }
            crate::stats::add_time(crate::stats::QUEUE_DRAIN, t.elapsed().as_nanos() as u64);
        }
    }

    /// M4DX_ENCODE_ASYNC=queue: queues an op for this queue's thread (started on first use).
    pub fn enqueue(self: &Arc<Self>, op: DeferredOp) {
        self.enqueue_with(|| op);
    }

    /// `enqueue` of an op made with the op queue locked (M4DX_WAIT_GATE numbers Waits and Signals in that order).
    pub fn enqueue_with(self: &Arc<Self>, op: impl FnOnce() -> DeferredOp) {
        let ticket = crate::encode_pool::ticket();
        let d = &self.deferred;
        let mut st = d.st.lock().unwrap_or_else(|e| e.into_inner());
        st.ops.push_back((op(), ticket));
        if !st.started {
            st.started = true;
            // SAFETY: a Queue is already used from any app thread (its mutable state is behind mutexes).
            struct SendWeak(std::sync::Weak<Queue>);
            unsafe impl Send for SendWeak {}
            let weak = SendWeak(Arc::downgrade(self));
            let d2 = d.clone();
            let r = std::thread::Builder::new().name("m4dx-submit".into()).stack_size(8 << 20).spawn(move || {
                let w = weak;
                Self::deferred_thread(w.0, d2)
            });
            if let Err(e) = r {
                eprintln!("m4dx: queue submit thread: {e}");
            }
        }
        drop(st);
        d.cv.notify_all();
    }

    fn deferred_thread(q: std::sync::Weak<Queue>, d: Arc<Deferred>) {
        unsafe { crate::encode_pool::set_interactive_qos() };
        if let Some(q) = q.upgrade() {
            q.idle.note_queue_thread();
        }
        loop {
            let (op, ticket) = {
                let mut st = d.st.lock().unwrap_or_else(|e| e.into_inner());
                st.busy = false;
                if st.ops.is_empty() {
                    crate::idle::mark(crate::idle::QT_IDLE);
                }
                d.cv.notify_all();
                loop {
                    if let Some(o) = st.ops.pop_front() {
                        st.busy = true;
                        break o;
                    }
                    if q.strong_count() == 0 {
                        return;
                    }
                    st = d.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                }
            };
            if let Some(q) = q.upgrade() {
                objc2::rc::autoreleasepool(|_| crate::stats::timed_cpu(crate::stats::SUBMIT_THREAD, crate::stats::SUBMIT_THREAD_CPU, || q.run_deferred(op)));
            }
            crate::encode_pool::finished(ticket);
        }
    }

    fn run_deferred(&self, op: DeferredOp) {
        match op {
            DeferredOp::Submit(streams) => {
                crate::idle::mark(crate::idle::QT_ENCODE);
                let lists: Vec<wire::m4dx_cmd_list> =
                    streams.iter().map(|s| wire::m4dx_cmd_list { data: s.as_ptr() as u64, size: s.len() as u64, enc: 0 }).collect();
                if let Err(e) = self.submit_now(&lists, true) {
                    eprintln!("m4dx: submit: {e}");
                }
            }
            DeferredOp::Signal(f, v, promised) => {
                crate::idle::mark(crate::idle::QT_SIGNAL);
                // The rewind check ran at the call (queue_signal): the GPU may have passed `v` since, through
                // another queue's later signal, and that must not turn this one into a CPU rewind.
                let mut st = self.lock_now();
                self.signal_gpu(&mut st, &f, v, promised);
                f.dequeued(v);
            }
            DeferredOp::Wait(f, ev, v) => {
                crate::idle::mark(crate::idle::QT_SIGNAL);
                let go = crate::gate::wait(self as *const Self as usize, &ev, v, || {
                    self.deferred.st.lock().unwrap_or_else(|e| e.into_inner()).drainers.1.map(|t| t.elapsed())
                });
                let mut st = self.lock_now();
                match go {
                    crate::gate::Go::Gpu { ev, .. } if crate::gpuevent::waits() => self.wait_gpu_event(&mut st, &ev, v),
                    crate::gate::Go::Gpu { .. } | crate::gate::Go::Encoded => self.wait_shared_event(&mut st, &f, &ev, v, false),
                    crate::gate::Go::Reached => self.wait_gpu(&mut st, &f, &ev, v),
                    crate::gate::Go::Ungated => self.wait_gpu_how(&mut st, &f, &ev, v, true),
                }
            }
            DeferredOp::Present(sc, back, sync_interval) => {
                crate::idle::mark(crate::idle::QT_PRESENT);
                if let Err(e) = crate::stats::timed(crate::stats::PRESENT_THREAD, || sc.present_now(&back, sync_interval, true)) {
                    // The app already got S_OK; a missing drawable (window occluded, 1 s timeout) repeats every frame.
                    static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                    if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
                        eprintln!("m4dx: present (queued): {e}");
                    }
                }
            }
        }
    }

    /// The GPU side of ID3D12CommandQueue::Wait: later commits on this queue start after `event` (`f`'s current
    /// event) reaches `value`. Call with the queue state locked.
    pub fn wait_gpu(&self, st: &mut QueueState, f: &crate::device::Fence, event: &ProtocolObject<dyn MTLSharedEvent>, value: u64) {
        self.wait_gpu_how(st, f, event, value, false);
    }

    /// `ungated`: the gate let the Wait go without knowing what ends it (`frame_waits`).
    pub(crate) fn wait_gpu_how(&self, st: &mut QueueState, f: &crate::device::Fence, event: &ProtocolObject<dyn MTLSharedEvent>, value: u64, ungated: bool) {
        // A GPU signal of the value was issued on the fence's GPU event: wait there (free on Apple8).
        if let Some(ev) = crate::gpuevent::on().then(|| f.gpu_wait_event(event, value, self as *const Self as usize)).flatten() {
            self.wait_gpu_event(st, &ev, value);
            return;
        }
        self.wait_shared_event(st, f, event, value, ungated);
    }

    /// `wait_gpu` on the fence's shared event.
    fn wait_shared_event(&self, st: &mut QueueState, f: &crate::device::Fence, event: &ProtocolObject<dyn MTLSharedEvent>, value: u64, ungated: bool) {
        if crate::gpuevent::on() {
            crate::passlog::line(|| format!("Ws {value} {}", event.signaledValue()));
            f.note_shared_wait(event, value);
        }
        // Reached already: later commits may start now, so nothing goes on the Metal queue. (A shared event's value is signalled
        // after the work before the signal. If a rewind lowers the fence later, the Wait was fulfilled before.)
        if event.signaledValue() >= value {
            crate::stats::count(crate::stats::WAITS_REACHED, 1);
            return;
        }
        st.waited = true;
        if crate::gpuevent::on() {
            self.flush_before_wait(st);
        }
        self.order_across_wait(st);
        crate::stats::count(crate::stats::SHARED_WAITS, 1);
        #[cfg(test)]
        crate::queue_fuzz::trace::add(self as *const Self as usize, || format!("wait shared {:x} {value} (at {})", event as *const _ as *const u8 as usize & 0xffffff, event.signaledValue()));
        self.mtl.waitForEvent_value(ProtocolObject::from_ref(event), value);
        Self::hold(st, event, None);
        if let Some(w) = st.frame_waits.as_mut().filter(|_| ungated || !f.wait_ends_on_gpu(event, value, self as *const Self as usize)) {
            w.push((Mtl(event.retain()), value));
        }
        if wait_check() {
            self.wait_check(st, f, event, value);
        }
    }

    /// M4DX_GPU_EVENT: the GPU side of a queue Wait on a fence's GPU event (another queue's, which it was asked to
    /// signal `value` on). Call with the queue state locked.
    pub fn wait_gpu_event(&self, st: &mut QueueState, ev: &ProtocolObject<dyn MTLEvent>, value: u64) {
        st.waited = true;
        crate::stats::count(crate::stats::GPU_EVENT_WAITS, 1);
        crate::passlog::line(|| format!("Wg {value}"));
        self.flush_before_wait(st);
        self.order_across_wait(st);
        #[cfg(test)]
        crate::queue_fuzz::trace::add(self as *const Self as usize, || format!("wait gpuev {:x} {value}", ev as *const _ as *const u8 as usize & 0xffffff));
        self.mtl.waitForEvent_value(ev, value);
    }

    /// M4DX_WAIT_CHECK=1: signals this queue's probe event right after a Wait and, when the GPU gets there,
    /// checks that the waited event has the value. Metal 4 lets a queue go past a waitForEvent that hasn't
    /// resolved after ~4 s, and (seen with HZD under M4DX running) past every queue wait in the system for a while,
    /// with no error (research/gpu_wait_contention.md). Outstanding waits are tracked for `wait_watchdog`.
    fn wait_check(&self, st: &mut QueueState, f: &crate::device::Fence, event: &ProtocolObject<dyn MTLSharedEvent>, value: u64) {
        if st.wait_probe.is_none() {
            let Some(e) = crate::evcount::shared_event(&self.device.mtl) else { return };
            st.wait_probe = Some((Mtl(e), 0));
        }
        let Some((probe, n)) = st.wait_probe.as_mut() else { return };
        *n += 1;
        self.mtl.signalEvent_value(ProtocolObject::from_ref(&**probe), *n);
        // At encode time: already reached, promised by a GPU signal some queue has encoded, or neither (only the
        // CPU or a Signal not issued yet can resolve it: the kind that can sit on the GPU for seconds).
        let kind = if event.signaledValue() >= value {
            0
        } else if f.gpu_promised(event, value) {
            1
        } else {
            crate::stats::count(crate::stats::WAIT_UNPROMISED, 1);
            2
        };
        let waited = Mtl(event.retain());
        let t = std::time::Instant::now();
        let id = WAIT_ID.fetch_add(1, Relaxed);
        {
            let mut w = OUTSTANDING.lock().unwrap_or_else(|e| e.into_inner());
            w.get_or_insert_with(|| {
                let _ = std::thread::Builder::new().name("m4dx-waitcheck".into()).spawn(wait_watchdog);
                Default::default()
            })
            .insert(id, Outstanding { t, value, kind, event: Mtl(event.retain()), warned: false });
        }
        let block = block2::RcBlock::new(move |_ev: NonNull<ProtocolObject<dyn MTLSharedEvent>>, _v: u64| {
            static BAD: AtomicU64 = AtomicU64::new(0);
            static LONG: AtomicU64 = AtomicU64::new(0);
            if let Some(w) = OUTSTANDING.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                w.remove(&id);
            }
            let got = waited.signaledValue();
            let ms = t.elapsed().as_secs_f64() * 1e3;
            let what = ["reached", "GPU-promised", "unpromised"][kind as usize];
            if got < value {
                crate::stats::count(crate::stats::WAIT_CHECK_BAD, 1);
                let k = BAD.fetch_add(1, Relaxed) + 1;
                if k <= 20 || k.is_power_of_two() {
                    eprintln!("m4dx: wait check: the GPU went past a queue Wait for value {value} ({what} when encoded) after {ms:.0} ms with the fence at {got} ({k} so far)");
                }
            } else if ms > 1000.0 {
                crate::stats::count(crate::stats::WAIT_LONG, 1);
                let k = LONG.fetch_add(1, Relaxed) + 1;
                if k <= 20 || k.is_power_of_two() {
                    eprintln!("m4dx: wait check: a queue Wait for value {value} ({what} when encoded) took {ms:.0} ms on the GPU ({k} so far)");
                }
            }
        });
        unsafe { probe.notifyListener_atValue_block(&crate::device::fence_listener().0, *n, block2::RcBlock::as_ptr(&block)) };
    }

    /// Every later commit of this queue starts after `event` reaches `value` (the swapchain's present queue:
    /// swapchain.rs). Call with the queue state locked.
    /// Unlike an ID3D12CommandQueue::Wait this doesn't set `waited`: with M4DX_GPU_EVENT a fence signalled right after
    /// (DXGI's frame-latency fence, after every Present) may complete before the wait resolves, as no app work is
    /// behind it, and every later commit still waits. Setting it would add an empty commit to almost every frame.
    pub(crate) fn wait_event_locked(&self, st: &mut QueueState, event: &ProtocolObject<dyn MTLEvent>, value: u64) {
        self.order_across_wait(st);
        self.mtl.waitForEvent_value(event, value);
    }

    /// Call before a waitForEvent that may not be reached yet. Measured on Apple8, against what MTL4CommandEncoder.h promises for queue
    /// barriers ("all work prior" on the queue): a barrier doesn't always order a commit after an earlier one of the same queue when an
    /// unresolved waitForEvent stands between them. The later one can run before the earlier one is done, more often with a
    /// queue signal behind the earlier one, but also without (bench/sigvis.m, research/queue_stall.md). So the next commit also waits for the queue's own timeline to reach the last commit before
    /// the wait, unless the CPU knows by then that it is done.
    pub(crate) fn order_across_wait(&self, st: &mut QueueState) {
        if st.tl.value() < st.next_value {
            if crate::gpuevent::on() {
                self.signal_pending_on_gpu(st, false);
            }
            st.own_wait = st.next_value;
        }
    }

    /// The Waits (`frame_waits`) since the last Present that the CPU can't see reached yet. None: they aren't all known. That is
    /// so at a swapchain's first Present and while the queue has several, whose frames share its Waits.
    pub(crate) fn take_frame_waits(st: &mut QueueState) -> Option<Vec<SharedWait>> {
        let one = st.swapchains == 1;
        let mut w = std::mem::replace(&mut st.frame_waits, one.then(Vec::new)).filter(|_| one)?;
        w.retain(|(ev, v)| ev.signaledValue() < *v);
        Some(w)
    }

    /// A swapchain with a window was made on this queue, or is gone. The record starts again at the next Present.
    pub(crate) fn count_swapchain(&self, made: bool) {
        let mut st = self.lock_now();
        st.swapchains = if made { st.swapchains + 1 } else { st.swapchains.saturating_sub(1) };
        st.frame_waits = None;
    }

    /// The CPU's view of this queue's timeline (value N: the Nth commit has completed).
    pub(crate) fn timeline(&self, st: &QueueState) -> Arc<crate::gpuevent::Timeline> {
        st.tl.clone()
    }

    /// ID3D12CommandQueue::Signal with the queue state locked.
    pub fn signal_locked(&self, st: &mut QueueState, f: &crate::device::Fence, value: u64) {
        if value < f.value() {
            // A GPU rewind: Metal can't lower an event, so let the queue's earlier work finish and
            // rewind on the CPU (rare: tests, and apps that reuse fences from 0).
            if !self.wait_idle(st) {
                eprintln!("m4dx: queue Signal with a lower fence value: the queue didn't go idle within 5 s");
            }
            f.cpu_signal(value);
            return;
        }
        self.signal_gpu(st, f, value, None);
    }

    /// The GPU-side part of `signal_locked`. `promised`: M4DX_GPU_EVENT, the GPU event the call promised it on.
    fn signal_gpu(&self, st: &mut QueueState, f: &crate::device::Fence, value: u64, promised: Option<Mtl<ProtocolObject<dyn MTLEvent>>>) {
        self.flush_for_signal(st);
        if crate::gpuevent::on() {
            // The fence's GPU event, if this queue owns it (Waits on other queues may use it).
            let evs = f.gpu_signal_events(value, promised, self as *const Queue as usize);
            // A GPU Wait on the shared event is pending, or several queues signal the fence: signal the shared
            // event on the GPU as without the flag (a forward would put a CPU round trip between the queues).
            let shared = f.shared_signal_wanted();
            // A Wait encoded since the last commit: a queue signalEvent waits only for earlier commits, not for a
            // waitForEvent no commit follows (research/compute_sideq.md), so commit an empty command buffer first,
            // for the GPU signals below as for the forward (whose commit must come after the Wait).
            if st.waited {
                crate::passlog::line(|| "Ge".to_string());
                if let Some(cb) = self.begin(st) {
                    self.end_and_commit(st, &cb);
                    crate::stats::count(crate::stats::GPU_EVENT_EMPTY_COMMITS, 1);
                }
            }
            for ev in &evs {
                #[cfg(test)]
                crate::queue_fuzz::trace::add(self as *const Self as usize, || format!("signal gpuev {:x} {value} after {}", &*ev.0 as *const _ as *const u8 as usize & 0xffffff, st.next_value));
                self.mtl.signalEvent_value(ev, value);
            }
            crate::stats::count(crate::stats::GPU_EVENT_SIGNALS, evs.len() as u64);
            if !shared {
                #[cfg(test)]
                crate::queue_fuzz::trace::add(self as *const Self as usize, || format!("forward {:x} {value} after {}", &*f.event() as *const _ as *const u8 as usize & 0xffffff, st.next_value));
                st.tl.forward(st.next_value, f.forward_target(value), value);
                return;
            }
            // Fence values this queue signalled earlier and forwards from the CPU (feedback handler) must not become
            // visible after this one, which the GPU sets as soon as it gets here: signal them on the GPU first
            // (the forwards still land, as no-ops). Without this, vkd3d test_fence_signal_ordering_raced_signal
            // saw fence = 2 with fence_alt = 0 after Signal(fence_alt, 1), Signal(fence, 2) on one queue
            // (fence also signalled by a second queue, so shared). M4DX_FORWARD_ORDER=0: off.
            self.signal_pending_on_gpu(st, forward_order());
            crate::passlog::line(|| format!("Gs {value}"));
        }
        let ev = f.begin_gpu_signal(value, &st.tl, st.next_value, st.waited);
        #[cfg(test)]
        crate::queue_fuzz::trace::add(self as *const Self as usize, || format!("signal shared {:x} {value} after {}", &*ev as *const _ as *const u8 as usize & 0xffffff, st.next_value));
        self.mtl.signalEvent_value(ProtocolObject::from_ref(&*ev), value);
        crate::stats::count(crate::stats::SHARED_SIGNALS, 1);
        Self::hold(st, &ev, Some(value));
    }

    /// Keeps `ev` (a fence's shared event a Wait, or a Signal of `signal`, was just encoded on) alive until the GPU is
    /// past that operation, whatever the app does with the fence (`Held`). Call with the queue state locked.
    fn hold(st: &mut QueueState, ev: &ProtocolObject<dyn MTLSharedEvent>, signal: Option<u64>) {
        Self::prune_held(st);
        st.held.push(Held { ev: Mtl(ev.retain()), retire: st.next_value + 1, signal });
    }

    /// Lets go of the held events whose operations the GPU is past.
    fn prune_held(st: &mut QueueState) {
        if st.held.is_empty() {
            return;
        }
        let done = st.tl.value();
        st.held.retain(|h| done < h.retire || h.signal.is_some_and(|v| h.ev.signaledValue() < v && done < h.retire + HELD_SLACK));
    }

    /// M4DX_GPU_EVENT: GPU signals of the queue's shared timeline (to the last commit) and, with `forwards`, of the shared
    /// events of the forwards still pending on it, encoded now: they run when the commits before them complete. The
    /// timeline first, so a CPU observer of a fence value finds the timestamp jobs of those commits due (timestamps::drain).
    fn signal_pending_on_gpu(&self, st: &mut QueueState, forwards: bool) {
        if st.tl_signalled < st.next_value {
            st.tl_signalled = st.next_value;
            self.mtl.signalEvent_value(ProtocolObject::from_ref(&*st.timeline.0), st.next_value);
            crate::stats::count(crate::stats::SHARED_SIGNALS, 1);
        }
        if !forwards {
            return;
        }
        for (target, v) in st.tl.take_unsignalled_forwards(st.next_value) {
            let (ev, below) = crate::device::Fence::begin_gpu_signal_state(&target, v, &st.tl, st.next_value, false);
            if below {
                #[cfg(test)]
                crate::queue_fuzz::trace::add(self as *const Self as usize, || format!("signal shared {:x} {v} (flush) after {}", &*ev as *const _ as *const u8 as usize & 0xffffff, st.next_value));
                self.mtl.signalEvent_value(ProtocolObject::from_ref(&*ev), v);
                crate::stats::count(crate::stats::SHARED_SIGNALS, 1);
                Self::hold(st, &ev, Some(v));
                crate::passlog::line(|| format!("Gf {v}"));
            }
        }
        st.tl.gpu_signalled(st.next_value);
    }

    /// M4DX_GPU_EVENT: called before encoding a queue Wait that may block. Metal 4 holds back the commit feedback of a
    /// command buffer still running when a waitForEvent is encoded after it on the same queue, until the wait ends
    /// (bench/fwdhold.m). Fence values forwarded from that feedback (Signals before the Wait) and the
    /// timeline would then wait for the Wait, and when the app needs one of those values to provide the waited one, the
    /// queues deadlock until Metal drops the wait after 4 s and lets the work behind it run early (tests/sync/
    /// waitfeedback.cpp; likely Hellblade's async compute GPU page faults on Apple8). So the timeline and the pending forwards
    /// are signalled on the GPU first, as without M4DX_GPU_EVENT; only if a forward is still pending and not signalled
    /// on the GPU yet (whatever else waits for held-back feedback, allocator and upload-ring reuse, deferred releases,
    /// only waits longer). M4DX_GPU_EVENT_FLUSH=0: off.
    fn flush_before_wait(&self, st: &mut QueueState) {
        // Not left out when only `tl.value()` says the GPU is done: a Signal on the shared path has signalled the timeline event on
        // the GPU then, and forwards registered after it (a second fence, the same commit) still need the feedback, which the
        // Wait would hold back (queue_fuzz.rs, `a_forward_behind_a_shared_signal`).
        if !crate::gpuevent::flush_on() || !st.tl.has_unsignalled_forwards() {
            return;
        }
        crate::stats::count(crate::stats::GPU_EVENT_WAIT_FLUSHES, 1);
        crate::passlog::line(|| format!("Wf {}", st.next_value));
        self.signal_pending_on_gpu(st, true);
    }

    /// Starts a command buffer on a free allocator. Call with the queue state locked.
    pub fn begin(&self, st: &mut QueueState) -> Option<Retained<ProtocolObject<dyn MTL4CommandBuffer>>> {
        self.device.commit_residency();
        let done = st.tl.value();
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
        crate::timestamps::begin(&cb);
        crate::faultlog::cb_begin(&cb);
        st.allocators[idx].1 = st.next_value + 1;
        Some(cb)
    }

    /// Experiment (M4DX_SIGNAL_FLUSH=1): before a queue Signal, a command buffer whose only encoder
    /// waits for all earlier work on this queue with Device visibility. It checks whether another
    /// queue (or the CPU, through the fence) can see stale data from this one: HZD syncs its copy
    /// queue to graphics through CPU fence checks only. Call with the queue state locked.
    pub fn flush_for_signal(&self, st: &mut QueueState) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var("M4DX_SIGNAL_FLUSH").is_ok_and(|v| v == "1")) {
            return;
        }
        let Some(cb) = self.begin(st) else { return };
        if let Some(enc) = new_cenc(&cb, "sigflush") {
            let all = MTLStages::Dispatch | MTLStages::Blit | MTLStages::Vertex | MTLStages::Fragment | MTLStages::Object | MTLStages::Mesh | MTLStages::Tile;
            enc.barrierAfterQueueStages_beforeStages_visibilityOptions(all, MTLStages::Dispatch | MTLStages::Blit, MTL4VisibilityOptions::Device);
            enc.endEncoding();
        }
        self.end_and_commit(st, &cb);
    }

    /// The start of an ExecuteCommandLists call: a command buffer whose only encoder waits for all
    /// earlier work on this queue and makes all later work wait for it, ended and ready to commit in
    /// front of the call's lists (same commit, so no extra timeline step). D3D12 orders separate calls;
    /// the lists of one call get no implicit barrier between them, so each list's own start only
    /// orders render-target and depth writes (Sync::default). None with M4DX_LIST_SYNC=1 (every list
    /// waits for all earlier work, the old behaviour) or M4DX_BARRIERS=none.
    /// Also None when everything committed earlier on this queue has completed: there is nothing to
    /// wait for, and the extra command buffer costs the commit ~30-80 µs of GPU time (frame replay,
    /// M5 Max), most of it on HZD's many one-copy submissions. M4DX_ECL_IDLE=0: always add it.
    /// The barrier only ever ordered work on this queue (MTL4 queue barriers don't cross queues).
    /// Dependencies on other queues come from ID3D12CommandQueue::Wait, a waitForEvent on this queue
    /// (queue_wait) that holds back every later commit whether or not the barrier is there.
    fn ecl_barrier(&self, st: &mut QueueState) -> Option<Mtl<ProtocolObject<dyn MTL4CommandBuffer>>> {
        if !self.ecl_barrier_wanted(st) {
            return None;
        }
        let cb = self.begin(st)?;
        crate::passlog::line(|| "X".to_string());
        encode_ecl_barrier(&cb)?;
        crate::timestamps::end(&cb);
        Some(Mtl(cb))
    }

    fn ecl_barrier_wanted(&self, st: &QueueState) -> bool {
        if list_sync_full() || barrier_mode() == 2 {
            return false;
        }
        let idle = ecl_idle_skip() && st.tl.value() >= st.next_value;
        #[cfg(test)]
        crate::queue_fuzz::trace::add(self as *const Self as usize, || format!("list after {}: barrier {}", st.next_value, !idle));
        !idle
    }

    /// Ends and commits a command buffer started with `begin`, then advances the timeline.
    pub fn end_and_commit(&self, st: &mut QueueState, cb: &ProtocolObject<dyn MTL4CommandBuffer>) {
        crate::timestamps::end(&cb);
        self.commit_ended(st, &[cb]);
    }

    /// `end_and_commit`, adding the command buffer's GPU span to M4DX_STATS slot `slot` (stereo: present and
    /// snapshot cost).
    pub fn end_and_commit_span(&self, st: &mut QueueState, cb: &ProtocolObject<dyn MTL4CommandBuffer>, slot: usize) {
        crate::timestamps::end(&cb);
        self.commit_ended_span(st, &[cb], Some(slot), None);
    }

    /// `end_and_commit` of the present pass of the frame whose last commit is `after` (the app's queue, its timeline value):
    /// M4DX_STATS measures how long after it the pass ran (`present_gap`). `slot`: as `end_and_commit_span`.
    pub fn end_and_commit_present(&self, st: &mut QueueState, cb: &ProtocolObject<dyn MTL4CommandBuffer>, slot: Option<usize>, after: Option<(usize, u64)>) {
        crate::timestamps::end(&cb);
        self.commit_ended_span(st, &[cb], slot, after);
    }

    /// Commits ended command buffers, in order, with one commit call; then advances the timeline.
    fn commit_ended(&self, st: &mut QueueState, cbs: &[&ProtocolObject<dyn MTL4CommandBuffer>]) {
        self.commit_ended_span(st, cbs, None, None)
    }

    /// NULL_GPU: a command buffer with nothing in it. The last 256 stay alive, longer than any is in flight.
    #[allow(clippy::type_complexity)]
    fn empty_command_buffer(&self) -> Option<Retained<ProtocolObject<dyn MTL4CommandBuffer>>> {
        static KEEP: Mutex<std::collections::VecDeque<(Mtl<ProtocolObject<dyn MTL4CommandBuffer>>, Mtl<ProtocolObject<dyn MTL4CommandAllocator>>)>> = Mutex::new(std::collections::VecDeque::new());
        let (cb, al) = (self.device.mtl.newCommandBuffer()?, self.device.mtl.newCommandAllocator()?);
        cb.beginCommandBufferWithAllocator(&al);
        cb.endCommandBuffer();
        let mut k = KEEP.lock().unwrap_or_else(|e| e.into_inner());
        k.push_back((Mtl(cb.clone()), Mtl(al)));
        if k.len() > 256 {
            k.pop_front();
        }
        Some(cb)
    }

    fn commit_ended_span(&self, st: &mut QueueState, cbs: &[&ProtocolObject<dyn MTL4CommandBuffer>], span: Option<usize>, after: Option<(usize, u64)>) {
        if cbs.is_empty() {
            return;
        }
        // Encoding may have created resources (upload-ring chunks); they must be resident too.
        self.device.commit_residency();
        // New targets are cleared before anything can read them.
        if let Some((ev, v)) = crate::texinit::before_commit(&self.device, &mut st.texinit) {
            self.order_across_wait(st);
            self.mtl.waitForEvent_value(ProtocolObject::from_ref(&*ev), v);
        }
        let own = std::mem::take(&mut st.own_wait);
        if own > st.tl.value() {
            crate::stats::count(crate::stats::OWN_WAITS, 1);
            #[cfg(test)]
            crate::queue_fuzz::trace::add(self as *const Self as usize, || format!("wait own {own}"));
            self.mtl.waitForEvent_value(ProtocolObject::from_ref(&*st.timeline.0), own);
        }
        let mut ptrs: Vec<NonNull<ProtocolObject<dyn MTL4CommandBuffer>>> = cbs.iter().map(|c| NonNull::from(*c)).collect();
        let empty = if NULL_GPU.load(std::sync::atomic::Ordering::Relaxed) { self.empty_command_buffer() } else { None };
        if let Some(cb) = &empty {
            ptrs = vec![NonNull::from(&**cb)];
        }
        // GPU-side failures (faults, invalid resources) are otherwise silent: log the first ones.
        let opts = MTL4CommitOptions::new();
        // Frame replay: GPU start/end of every commit, tagged with the frame it was committed in.
        let timing = COMMIT_TIMING.get().map(|_| (COMMIT_TAG.load(std::sync::atomic::Ordering::Relaxed), ptrs.len()));
        // M4DX_IDLE_PROBE: who committed, and when, for the GPU-idle attribution.
        let probe = self.idle.commit_rec();
        let _probe = crate::idle::scope(crate::idle::COMMIT);
        // M4DX_TS_MODE=cpu: CPU jobs and timestamp values of these command buffers, done at completion.
        let ts_batches = crate::timestamps::committed(cbs, &st.timeline, st.next_value + 1);
        // M4DX_GPU_EVENT: the feedback handler advances the CPU's view of the timeline (no shared-event signal).
        let tl = crate::gpuevent::on().then(|| (st.tl.clone(), st.next_value + 1));
        let gpu_event = tl.is_some();
        // For the GPU-error line: which queue, timeline value and frame tag this commit is (matches the
        // M4DX_PASSLOG `S <queue> <tag>` lines), and how many command buffers it carries.
        let who = (self as *const Self as usize, st.next_value + 1, COMMIT_TAG.load(std::sync::atomic::Ordering::Relaxed), ptrs.len());
        let handler = block2::RcBlock::new(move |fb: NonNull<ProtocolObject<dyn MTL4CommitFeedback>>| {
            static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if let Some(b) = &ts_batches {
                crate::timestamps::completed(b);
            }
            // After the timestamp jobs: a fence forwarded here has them written.
            #[cfg(test)]
            crate::queue_fuzz::trace::done(who.0, who.1, unsafe { fb.as_ref() });
            if let Some((t, v)) = &tl {
                t.complete(*v);
            }
            let fb = unsafe { fb.as_ref() };
            crate::stats::gpu_span(fb.GPUStartTime(), fb.GPUEndTime());
            crate::stats::gpu_end(who.0, who.1, fb.GPUEndTime(), after);
            if let Some(slot) = span {
                crate::stats::add_time(slot, ((fb.GPUEndTime() - fb.GPUStartTime()).max(0.0) * 1e9) as u64);
            }
            if let Some(r) = probe {
                crate::idle::feedback(r, fb.GPUStartTime(), fb.GPUEndTime());
            }
            if let Some(e) = fb.error() {
                crate::stats::count(crate::stats::GPU_ERRORS, 1);
                // The first 20, then every power of two: a long run of failing commits stays visible.
                let k = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if k <= 20 || k.is_power_of_two() {
                    let (q, value, tag, n) = who;
                    eprintln!("m4dx: GPU error {}: {} ({k} commits with errors so far) queue {q:x} value {value} tag {tag} cbs {n} gpu {:.6}..{:.6}", e.code(), e.localizedDescription(), fb.GPUStartTime(), fb.GPUEndTime());
                    // `gpu`: when it ran (seconds, 0 if Metal has no time): a hung commit started, those behind it may not have.
                    // The full error: MTL4 reports most GPU faults as code 1 ("timeout"), the errors under it say more.
                    if k <= 3 {
                        eprintln!("m4dx: GPU error {k} detail: {}", nserror_text(&e, 0));
                    }
                    crate::passlog::line(|| format!("!E {q:x} {value} {tag} {}", e.code()));
                }
                crate::faultlog::error(who.0 as u64, who.1, e.code() as u64);
            }
            if let (Some((tag, n)), Some(hook)) = (timing, COMMIT_TIMING.get()) {
                hook(tag, fb.GPUStartTime(), fb.GPUEndTime(), n);
            }
        });
        unsafe {
            opts.addFeedbackHandler(block2::RcBlock::as_ptr(&handler));
            self.mtl.commit_count_options(NonNull::new(ptrs.as_mut_ptr()).unwrap(), ptrs.len(), &opts);
        }
        crate::stats::count(crate::stats::COMMITS, 1);
        st.next_value += 1;
        #[cfg(test)]
        crate::queue_fuzz::trace::add(self as *const Self as usize, || format!("commit {}", st.next_value));
        crate::faultlog::rec(crate::faultlog::Ev::Commit, self as *const Self as u64, st.next_value, ptrs.len() as u64);
        for cb in cbs {
            crate::faultlog::cb_commit(cb, self as *const Self as u64, st.next_value);
        }
        if !gpu_event {
            self.mtl.signalEvent_value(ProtocolObject::from_ref(&*st.timeline.0), st.next_value);
            crate::stats::count(crate::stats::SHARED_SIGNALS, 1);
        }
        st.waited = false;
        st.submitted.store(st.next_value, std::sync::atomic::Ordering::Release);
        Self::prune_held(st);
        self.device.reap_released();
    }

    /// Encodes the lists of one submission in parallel, each in its own encode context, then commits
    /// all their command buffers in order with one commit. A list that has to wait for the GPU
    /// mid-stream (DEFERRED) is encoded serially at its place instead.
    fn submit_parallel(&self, streams: &[&[u8]]) -> Result<(), &'static str> {
        crate::stats::count(crate::stats::PARALLEL, 1);
        let mut st = self.lock_now();
        self.device.commit_residency();
        let done = st.tl.value();
        let window = (done, st.next_value + 1);
        let mut ctxs: Vec<EncodeContext> = Vec::with_capacity(streams.len());
        while ctxs.len() < streams.len() {
            match st.ctxs.iter().position(|(_, r)| *r <= done) {
                Some(i) => ctxs.push(st.ctxs.swap_remove(i).0),
                None => ctxs.push(EncodeContext::create(&self.device).ok_or("no encode context")?),
            }
        }
        let results: Vec<Result<Vec<Mtl<ProtocolObject<dyn MTL4CommandBuffer>>>, &'static str>> = std::thread::scope(|s| {
            let handles: Vec<_> = ctxs.iter_mut().zip(streams).map(|(ctx, bytes)| s.spawn(move || ctx.encode(bytes, window))).collect();
            handles.into_iter().map(|h| h.join().unwrap_or(Err("encode thread panicked"))).collect()
        });
        let mut pending: Vec<Mtl<ProtocolObject<dyn MTL4CommandBuffer>>> = Vec::new();
        pending.extend(self.ecl_barrier(&mut st));
        crate::stats::barrier_kind("ecl", 0, 0);
        let mut err = Ok(());
        for (r, bytes) in results.into_iter().zip(streams) {
            match r {
                Ok(cbs) => pending.extend(cbs),
                Err(e) if e == DEFERRED => {
                    let refs: Vec<&ProtocolObject<dyn MTL4CommandBuffer>> = pending.iter().map(|c| &*c.0).collect();
                    self.commit_ended(&mut st, &refs);
                    pending.clear();
                    let cb = self.begin(&mut st).ok_or("no command buffer")?;
                    let mut up = std::mem::take(&mut st.upload);
                    let r = self.enc.encode_stream(&mut up, &mut QueueSink { q: self, st: &mut st }, cb, bytes);
                    st.upload = up;
                    match r {
                        Ok(cb) => self.end_and_commit(&mut st, &cb),
                        Err(e) => err = Err(e),
                    }
                }
                Err(e) => err = Err(e),
            }
        }
        let refs: Vec<&ProtocolObject<dyn MTL4CommandBuffer>> = pending.iter().map(|c| &*c.0).collect();
        self.commit_ended(&mut st, &refs);
        let retire = st.next_value;
        st.ctxs.extend(ctxs.into_iter().map(|c| (c, retire)));
        err
    }

    /// M4DX_QUEUE_THREADS (queue mode): encodes the lists of one call in chunks (`plan_chunks`), the first
    /// on this thread, the others on the helper threads (each in its own encode context, as
    /// `submit_parallel`), and commits each chunk as soon as it and every chunk before it are encoded.
    /// A chunk no helper has started yet, or one that has to wait for the GPU mid-stream or upscales (DEFERRED), is
    /// encoded here at its place. Inside a chunk the lists share one command buffer and may carry a
    /// render pass across their boundary as in `submit_now`; the plan cuts only where no pass carries
    /// over, and the ECL barrier is the first encoder of the first chunk.
    ///
    /// What else one list hands the next in `submit_now` (the barrier state, SyncTail, with
    /// M4DX_LIST_CARRY & co., and the discard state, discard::Ecl) crosses the chunk boundaries too, in
    /// submission order: a helper encodes its chunk from a predicted start state (`ChunkIn`: what that
    /// chunk began with the last time, `QueueState::chunk_hist`), and the chunk is committed only if the
    /// previous chunk actually ended in that state; otherwise it is encoded again here from the actual
    /// one. Either way the call is encoded as `submit_now` would encode it.
    pub(crate) fn submit_chunks(&self, streams: &[&[u8]], starts: &[usize]) -> Result<(), &'static str> {
        let mut st = self.lock_now();
        let done = st.tl.value();
        st.inflight.retain(|(_, v)| *v > done);
        crate::passlog::line(|| format!("S {:x} {}", self as *const _ as usize, COMMIT_TAG.load(std::sync::atomic::Ordering::Relaxed)));
        self.device.commit_residency();
        let window = (done, st.next_value + 1);
        let ranges: Vec<std::ops::Range<usize>> =
            starts.iter().enumerate().map(|(i, &a)| a..starts.get(i + 1).copied().unwrap_or(streams.len())).collect();
        let tailed = tail_wanted();
        // The discard state's scan covers the whole call, as in submit_now; each chunk starts at its
        // first list's position.
        let scan = (crate::discard::mode() != 0).then(|| crate::discard::Scan::build(streams));
        let bases = match &scan {
            Some(s) if !s.is_empty() => crate::discard::list_bases(streams),
            _ => vec![0; streams.len()],
        };
        let ecl_at = |undef: crate::discard::Undef, list: usize| scan.as_ref().map(|s| crate::discard::Ecl { undef, scan: s.clone(), base: bases[list] });
        let fresh = || ChunkIn { tail: tailed.then(SyncTail::default), undef: crate::discard::Undef::default() };
        let n = streams.len();
        let last = ranges.len() - 1;
        // Per chunk after the first: the start state for a helper, None if this thread encodes it (M4DX_TUNE, an upscale).
        let guesses: Vec<Option<ChunkIn>> =
            ranges[1..].iter().map(|r| if st.upscale_cuts.contains(&(n, r.start)) { None } else { st.chunk_hist.guess((n, r.start), fresh) }).collect();
        // Every context first: once a job is queued this call must not return before taking it back.
        let sent = guesses.iter().flatten().count();
        let mut ctxs: Vec<EncodeContext> = Vec::with_capacity(sent);
        while ctxs.len() < sent {
            match st.ctxs.iter().position(|(_, r)| *r <= done) {
                Some(i) => ctxs.push(st.ctxs.swap_remove(i).0),
                None => ctxs.push(EncodeContext::create(&self.device).ok_or("no encode context")?),
            }
        }
        let mut ctxs = ctxs.into_iter();
        let jobs: Vec<Option<Arc<ChunkJob>>> = ranges[1..]
            .iter()
            .enumerate()
            .zip(guesses)
            .map(|((k, r), guess)| {
                let (guess, ctx) = (guess?, ctxs.next()?);
                let job = Arc::new(ChunkJob {
                    st: Mutex::new(ChunkState::Queued(ctx)),
                    cv: std::sync::Condvar::new(),
                    lists: streams[r.clone()].iter().map(|s| (s.as_ptr() as usize, s.len())).collect(),
                    window,
                    ecl: ecl_at(guess.undef.clone(), r.start),
                    input: guess,
                    last: k + 1 == last,
                });
                let j = job.clone();
                crate::encode_pool::helper(Box::new(move || j.run()));
                Some(job)
            })
            .collect();
        crate::stats::count(crate::stats::QUEUE_CHUNKS, jobs.len() as u64);
        crate::stats::barrier_kind("ecl", 0, 0);
        let ecl_barrier = self.ecl_barrier_wanted(&st);
        let first = fresh();
        let mut err = self.encode_chunk_here(&mut st, &streams[ranges[0].clone()], ecl_barrier, first.tail, ecl_at(first.undef, 0), false);
        let mut back: Vec<EncodeContext> = Vec::with_capacity(jobs.len());
        for (k, (job, r)) in jobs.iter().zip(&ranges[1..]).enumerate() {
            let taken = job.as_ref().map(|job| {
                let mut g = job.st.lock().unwrap_or_else(|e| e.into_inner());
                if matches!(*g, ChunkState::Running) {
                    let t = std::time::Instant::now();
                    let _probe = crate::idle::scope(crate::idle::QT_PAR_WAIT);
                    while matches!(*g, ChunkState::Running) {
                        g = job.cv.wait(g).unwrap_or_else(|e| e.into_inner());
                    }
                    crate::stats::add_time(crate::stats::QUEUE_PAR_WAIT, t.elapsed().as_nanos() as u64);
                }
                std::mem::replace(&mut *g, ChunkState::Taken)
            });
            let (res, ts, held) = match taken {
                None => (None, None, None),
                Some(ChunkState::Queued(ctx)) => {
                    back.push(ctx);
                    (None, None, None)
                }
                Some(ChunkState::Done(ctx, res, ts, held)) => {
                    back.push(ctx);
                    (Some(res), ts, Some(held))
                }
                Some(ChunkState::Running | ChunkState::Taken) => continue,
            };
            let Ok(prev) = err else { continue };
            // What this chunk actually starts from: the previous chunk's end state.
            let input = ChunkIn { tail: prev.tail, undef: prev.undef };
            let here = |q: &Queue, st: &mut QueueState, input: ChunkIn| {
                q.encode_chunk_here(st, &streams[r.clone()], false, input.tail, ecl_at(input.undef, r.start), k + 1 == last)
            };
            // M4DX_TS_MODE=cpu: the chunk's timestamp work applied in queue order, if it still holds.
            let encoded = job.as_ref().filter(|_| matches!(res, Some(Ok(_))));
            let spec_ok = encoded.is_some_and(|j| !prev.carried && input == j.input) && crate::timestamps::spec_apply(ts);
            if let Some(j) = encoded.filter(|_| !spec_ok) {
                crate::stats::barrier_kind(Self::spec_miss_why(prev.carried, &input, &j.input), 0, 0);
            }
            // M4DX_TUNE: was the guess right, sent or not?
            let right = !prev.carried && st.chunk_hist.expected((n, r.start), &input);
            if job.is_none() {
                crate::stats::count(if right { crate::stats::TUNE_KEPT_RIGHT } else { crate::stats::TUNE_KEPT_WRONG }, 1);
            }
            st.chunk_hist.learn((n, r.start), input.clone(), right, right && res.is_some() && !spec_ok);
            let upscales = crate::upscale::encoded_here();
            // M4DX_STATS: count the helper's encode only if it is committed.
            match held {
                Some(h) if spec_ok => h.apply(),
                Some(h) => h.drop_counts(),
                None => {}
            }
            err = match res {
                Some(Ok((groups, log, out))) if spec_ok => {
                    crate::stats::count(crate::stats::QUEUE_SPEC_HIT, 1);
                    if crate::passlog::on() {
                        crate::passlog::write(&log);
                    }
                    for cbs in &groups {
                        let refs: Vec<&ProtocolObject<dyn MTL4CommandBuffer>> = cbs.iter().map(|c| &*c.0).collect();
                        self.commit_ended(&mut st, &refs);
                    }
                    crate::stats::count(crate::stats::QUEUE_CHUNKS, groups.len() as u64 - 1);
                    Ok(out)
                }
                // Encoded from another start state than the actual one: dropped (never committed).
                Some(Ok(_)) => {
                    crate::stats::count(crate::stats::QUEUE_SPEC_MISS, 1);
                    here(self, &mut st, input)
                }
                Some(Err(e)) if e != DEFERRED => Err(e),
                _ => here(self, &mut st, input),
            };
            // No upscale in what this thread encoded, or a helper's work was used: back to the rule above.
            if crate::upscale::encoded_here() != upscales {
                st.upscale_cuts.insert((n, r.start));
            } else {
                st.upscale_cuts.remove(&(n, r.start));
            }
        }
        let retire = st.next_value;
        st.ctxs.extend(back.into_iter().map(|c| (c, retire)));
        if crate::env_flags::verify_copies() || crate::env_flags::sync() {
            self.wait_idle(&st);
        }
        if crate::env_flags::verify_copies() {
            let done: Vec<_> = VERIFY.lock().unwrap().drain(..).collect();
            for (t, src, c) in &done {
                verify_copy(t, src, c, "copy");
            }
            VERIFIED.lock().unwrap().extend(done);
        }
        err.map(|_| ())
    }

    /// M4DX_STATS: why a helper's chunk was encoded again (as a `barrier_kinds` entry `spec_miss_<why>:0x0>0x0`): the
/// previous chunk carried a pass into it, or the first part of its predicted start state that differed.
fn spec_miss_why(carried: bool, actual: &ChunkIn, guess: &ChunkIn) -> &'static str {
    if carried {
        return "spec_miss_carried";
    }
    match (&actual.tail, &guess.tail) {
        (Some(a), Some(g)) if a != g => {
            if a.pending != g.pending {
                "spec_miss_pending"
            } else if a.attachments != g.attachments {
                "spec_miss_attachments"
            } else if a.geo_wait != g.geo_wait || a.geo_res != g.geo_res {
                "spec_miss_geo"
            } else if a.uav_access != g.uav_access || a.uav_geo_deferred != g.uav_geo_deferred {
                "spec_miss_uav"
            } else {
                "spec_miss_states"
            }
        }
        (a, g) if a != g => "spec_miss_tail",
        _ if actual.undef != guess.undef => "spec_miss_undef",
        _ => "spec_miss_timestamps",
    }
}

/// One chunk of `submit_chunks` on the queue's thread: its lists in one command buffer, committed (and
    /// at list boundaries where `chunk_due`, as `submit_now`). `ecl_barrier`: the ExecuteCommandLists
    /// barrier first. `tail` / `ecl`: the state the chunk starts from (`ChunkIn`); `last`: the call's last
    /// chunk. Returns the state it ends with.
    fn encode_chunk_here(
        &self,
        st: &mut QueueState,
        lists: &[&[u8]],
        ecl_barrier: bool,
        mut tail: Option<SyncTail>,
        mut ecl: Option<crate::discard::Ecl>,
        last: bool,
    ) -> Result<ChunkOut, &'static str> {
        let mut c = self.begin(st).ok_or("no command buffer")?;
        if ecl_barrier {
            crate::passlog::line(|| "X".to_string());
            if enc_fold() && !lists.is_empty() {
                ecl_open(&c)?;
            } else {
                encode_ecl_barrier(&c).ok_or("no compute encoder")?;
            }
        }
        let tailed = tail.is_some();
        let mut carry: Option<Carry> = None;
        let mut clears: Vec<PendingClear> = Vec::new();
        let mut group_start = (encoders_here(), std::time::Instant::now());
        for (i, bytes) in lists.iter().enumerate() {
            let mut up = std::mem::take(&mut st.upload);
            let cl = (tailed && clear_carry()).then_some((&mut clears, i + 1 < lists.len()));
            let r = self.enc.encode_stream_carry(&mut up, &mut QueueSink { q: self, st: &mut *st }, c, bytes, Some(&mut carry), tailed.then_some(&mut tail), ecl.as_mut(), cl);
            st.upload = up;
            if crate::passlog::on() {
                crate::passlog::write(&["L s".to_string()]);
                crate::passlog::write(&crate::passlog::take());
            }
            c = r?;
            if carry.is_none() && clears.is_empty() && i + 1 < lists.len() && chunk_due(group_start) {
                crate::stats::count(crate::stats::QUEUE_CHUNKS, 1);
                self.end_and_commit(st, &c);
                c = self.begin(st).ok_or("no command buffer")?;
                group_start = (encoders_here(), std::time::Instant::now());
            }
        }
        let carried = match carry.take() {
            Some(k) => {
                end_chunk_carry(k, &mut ecl, &c, last);
                if crate::passlog::on() {
                    crate::passlog::write(&crate::passlog::take());
                }
                !last
            }
            None => false,
        };
        ecl_close(&c);
        crate::passlog::line(|| "U p".to_string());
        self.end_and_commit(st, &c);
        Ok(ChunkOut { tail, undef: ecl.map(|e| e.undef).unwrap_or_default(), carried })
    }

    /// Blocks until everything committed so far has completed.
    /// (timeline value the GPU passed, value of the last commit).
    pub(crate) fn timeline_values(&self, st: &QueueState) -> (u64, u64) {
        (st.tl.value(), st.next_value)
    }

    pub fn wait_idle(&self, st: &QueueState) -> bool {
        st.tl.wait(st.next_value, 5000)
    }

    pub fn submit(self: &Arc<Self>, lists: &[wire::m4dx_cmd_list]) -> Result<(), &'static str> {
        if crate::encode_pool::deferred_submit() && !crate::capture::on() {
            let streams: Vec<Vec<u8>> = lists
                .iter()
                .filter(|l| l.data != 0 && l.size != 0)
                .map(|l| unsafe { std::slice::from_raw_parts(l.data as *const u8, l.size as usize) }.to_vec())
                .collect();
            if !streams.is_empty() {
                self.enqueue(DeferredOp::Submit(streams));
            }
            return Ok(());
        }
        self.drain();
        self.submit_now(lists, false)
    }

    /// `one_cb` (M4DX_ENCODE_ASYNC=queue): the start-of-call barrier goes into the lists' command buffer
    /// instead of one of its own, so a call is one command buffer and one commit.
    fn submit_now(&self, lists: &[wire::m4dx_cmd_list], one_cb: bool) -> Result<(), &'static str> {
        // M4DX_STEREO=sbs: the right eye's lists follow the call's own (stereo_sbs.rs).
        let sbs;
        let own = lists;
        let lists = if crate::stereo_sbs::active() {
            sbs = crate::stereo_sbs::extend(self, lists);
            sbs.as_ref().map_or(lists, |e| &e.lists[..])
        } else {
            lists
        };
        if crate::stereo::hooked() {
            return self.submit_stereo(lists, own, one_cb);
        }
        self.submit_lists(lists, one_cb)
    }

    /// `submit_now` with M4DX_STEREO_TRACE tracing a frame or the stereo UI cut on (stereo_cut.rs): the call is
    /// split at the list boundaries where the cut wants a snapshot, with the snapshot's copy in between.
    #[cold]
    /// `own`: the call's own lists (without the sbs right eye's): the cut analyses those, so its roles and snapshots
    /// are the game's eye, never a right-eye twin.
    fn submit_stereo(&self, lists: &[wire::m4dx_cmd_list], own: &[wire::m4dx_cmd_list], one_cb: bool) -> Result<(), &'static str> {
        let streams: Vec<&[u8]> = lists
            .iter()
            .filter(|l| l.data != 0 && l.size != 0)
            .map(|l| unsafe { std::slice::from_raw_parts(l.data as *const u8, l.size as usize) })
            .collect();
        crate::stereo::on_submit(&streams);
        let Some(cuts) = crate::stereo_cut::on_submit(self as *const Queue as usize, own) else {
            return self.submit_lists(lists, one_cb);
        };
        let mut start = 0;
        for (i, snap) in cuts {
            // The own list's place among all of them (sbs interleaves right-eye lists).
            let i = lists.iter().position(|l| l.data == own[i].data && l.size == own[i].size).unwrap_or(i).max(start);
            if let Some((at, src, dst)) = snap.mid {
                // Mid-list scene snapshot: the list again with a whole-texture copy recorded where the pass ends (the
                // encoder orders it like any copy in the list); encoded here (enc 0), not by the async encoder.
                let l = lists[i];
                let bytes = unsafe { std::slice::from_raw_parts(l.data as *const u8, l.size as usize) };
                let at = at.min(bytes.len());
                let mut c: wire::m4dx_cmd_copy_texture = unsafe { std::mem::zeroed() };
                c.h = wire::m4dx_cmd_header { op: wire::M4DX_OP_COPY_TEXTURE as u16, flags: 0, size: std::mem::size_of::<wire::m4dx_cmd_copy_texture>() as u32 };
                c.src = src;
                c.dst = dst;
                let rec = unsafe { std::slice::from_raw_parts(&c as *const _ as *const u8, std::mem::size_of_val(&c)) };
                let mut v = Vec::with_capacity(bytes.len() + rec.len());
                v.extend_from_slice(&bytes[..at]);
                v.extend_from_slice(rec);
                v.extend_from_slice(&bytes[at..]);
                let mut part: Vec<wire::m4dx_cmd_list> = lists[start..i].to_vec();
                part.push(wire::m4dx_cmd_list { data: v.as_ptr() as u64, size: v.len() as u64, enc: 0 });
                self.submit_lists(&part, one_cb)?;
                drop(v);
            } else {
                self.submit_lists(&lists[start..=i], one_cb)?;
            }
            crate::stereo_cut::snapshot(self, &snap);
            start = i + 1;
        }
        if start < lists.len() { self.submit_lists(&lists[start..], one_cb) } else { Ok(()) }
    }

    fn submit_lists(&self, lists: &[wire::m4dx_cmd_list], one_cb: bool) -> Result<(), &'static str> {
        let streams: Vec<&[u8]> = lists
            .iter()
            .filter(|l| l.data != 0 && l.size != 0)
            .map(|l| unsafe { std::slice::from_raw_parts(l.data as *const u8, l.size as usize) })
            .collect();
        crate::stats::count(crate::stats::LISTS, streams.len() as u64);
        if streams.len() >= 2 && parallel_encode() && lists.iter().all(|l| l.enc == 0) {
            return self.submit_parallel(&streams);
        }
        // M4DX_QUEUE_THREADS > 1: the call's chunks are encoded in parallel and committed in order.
        if one_cb && streams.len() >= 2 && crate::encode_pool::queue_threads() > 1 {
            if let Some(starts) = plan_chunks(&streams) {
                return self.submit_chunks(&streams, &starts);
            }
        }
        // M4DX_ENCODE_ASYNC: the lists' encodes finish before the queue is locked (each one encoded here
        // if no pool thread has started it).
        if crate::encode_pool::active() {
            let _probe = crate::idle::scope(crate::idle::QT_ECL_WAIT);
            crate::stats::timed(crate::stats::ECL_WAIT, || {
                for l in lists.iter().filter(|l| l.enc != 0) {
                    if let Some(e) = unsafe { crate::handles::encoded(l.enc) } {
                        e.wait();
                    }
                }
            });
        }
        let mut st = self.lock_now();
        let done = st.tl.value();
        st.inflight.retain(|(_, v)| *v > done);
        let mut cb: Option<Retained<ProtocolObject<dyn MTL4CommandBuffer>>> = None;
        // Command buffers of consecutive lists encoded at Close, committed together with one commit.
        let mut pending: Vec<Mtl<ProtocolObject<dyn MTL4CommandBuffer>>> = Vec::new();
        crate::passlog::line(|| format!("S {:x} {}", self as *const _ as usize, COMMIT_TAG.load(std::sync::atomic::Ordering::Relaxed)));
        // one_cb: Some(true) = the barrier still has to go into the first command buffer begun below.
        let mut ecl_in_cb = None;
        // one_cb: a render pass left open at the end of a list, for the next list to continue (Carry).
        let mut carry: Option<Carry> = None;
        // one_cb with tail_wanted: the barrier state one list hands to the next (SyncTail). The first
        // list starts from an empty one: the call's barrier, or an idle queue, ordered all earlier work.
        let tailed = one_cb && tail_wanted();
        let mut tail: Option<SyncTail> = tailed.then(SyncTail::default);
        // one_cb: the call's lists are encoded here, together and in order, so what DiscardResource and
        // aliasing barriers make undefined carries from one list to the next (load and store actions).
        let mut ecl = (one_cb && crate::discard::mode() != 0 && lists.iter().all(|l| l.enc == 0))
            .then(|| crate::discard::Ecl { scan: crate::discard::Scan::build(&streams), ..Default::default() });
        if one_cb {
            ecl_in_cb = Some(self.ecl_barrier_wanted(&st));
        } else {
            pending.extend(self.ecl_barrier(&mut st));
        }
        crate::stats::barrier_kind("ecl", 0, 0);
        let mut held: Vec<Arc<Encoded>> = Vec::new();
        // one_cb with M4DX_QUEUE_CHUNK / _US: (encoders, time) when the current command buffer began.
        let (chunk_enc, chunk_us) = if one_cb { crate::encode_pool::queue_chunk() } else { (0, 0) };
        let chunked = chunk_enc != 0 || chunk_us != 0;
        let mut chunk_start = (encoders_here(), std::time::Instant::now());
        let last_list = lists.iter().rposition(|l| l.data != 0 && l.size != 0);
        // M4DX_CLEAR_FOLD=l: clears pending at a list's end, handed to the next list (all encoded here, in order).
        let clear_lists = one_cb && tailed && clear_carry() && lists.iter().all(|l| l.enc == 0);
        let mut clears: Vec<PendingClear> = Vec::new();
        let flush = |q: &Queue, st: &mut QueueState, pending: &mut Vec<Mtl<ProtocolObject<dyn MTL4CommandBuffer>>>, held: &mut Vec<Arc<Encoded>>| {
            if pending.is_empty() {
                return;
            }
            let refs: Vec<&ProtocolObject<dyn MTL4CommandBuffer>> = pending.iter().map(|c| &*c.0).collect();
            q.commit_ended(st, &refs);
            let v = st.next_value;
            st.inflight.extend(held.drain(..).map(|e| (e, v)));
            pending.clear();
        };
        for (i, list) in lists.iter().enumerate() {
            // Encoded at Close and not committed yet: queue its buffers for one commit.
            if list.enc != 0 {
                if let Some(e) = unsafe { crate::handles::encoded(list.enc) } {
                    if let Some((cbs, log)) = e.take() {
                        if let Some(c) = cb.take() {
                            self.end_and_commit(&mut st, &c);
                        }
                        if crate::passlog::on() {
                            crate::passlog::write(&["L".to_string()]);
                            crate::passlog::write(&log);
                        }
                        pending.extend(cbs);
                        held.push(e);
                        // Its state is unknown: the next list starts conservatively.
                        tail = None;
                        continue;
                    }
                }
            }
            if list.data == 0 || list.size == 0 {
                continue;
            }
            flush(self, &mut st, &mut pending, &mut held);
            let bytes = unsafe { std::slice::from_raw_parts(list.data as *const u8, list.size as usize) };
            let c = match cb.take() {
                Some(c) => c,
                None => {
                    chunk_start = (encoders_here(), std::time::Instant::now());
                    let c = self.begin(&mut st).ok_or("no command buffer")?;
                    if ecl_in_cb == Some(true) {
                        ecl_in_cb = Some(false);
                        crate::passlog::line(|| "X".to_string());
                        if enc_fold() {
                            ecl_open(&c)?;
                        } else {
                            encode_ecl_barrier(&c).ok_or("no compute encoder")?;
                        }
                    }
                    c
                }
            };
            let mut up = std::mem::take(&mut st.upload);
            let cl = clear_lists.then_some((&mut clears, last_list.is_some_and(|l| l > i)));
            let r = self.enc.encode_stream_carry(&mut up, &mut QueueSink { q: self, st: &mut st }, c, bytes, one_cb.then_some(&mut carry), tailed.then_some(&mut tail), ecl.as_mut(), cl);
            st.upload = up;
            if crate::passlog::on() {
                crate::passlog::write(&["L s".to_string()]);
                crate::passlog::write(&crate::passlog::take());
            }
            let c = r?;
            // Chunked commit: at this list boundary (not the call's last list, and no render pass carried
            // into the next list) commit what this command buffer holds so the GPU can start on it.
            if chunked && carry.is_none() && clears.is_empty() && last_list.is_some_and(|l| l > i) {
                let n = encoders_here().wrapping_sub(chunk_start.0);
                if (chunk_enc != 0 && n >= chunk_enc) || (chunk_us != 0 && chunk_start.1.elapsed().as_micros() as u64 >= chunk_us) {
                    crate::passlog::line(|| format!("U {n}"));
                    crate::stats::count(crate::stats::QUEUE_CHUNKS, 1);
                    self.end_and_commit(&mut st, &c);
                    continue;
                }
            }
            cb = Some(c);
        }
        flush(self, &mut st, &mut pending, &mut held);
        if let Some(k) = carry.take() {
            let mut e = ecl.take().unwrap_or_default();
            k.end(&e.scan, u32::MAX, &mut e.undef);
            if crate::passlog::on() {
                crate::passlog::write(&crate::passlog::take());
            }
        }
        if let Some(c) = cb {
            self.end_and_commit(&mut st, &c);
        }
        let verify = crate::env_flags::verify_copies();
        if verify || crate::env_flags::sync() {
            self.wait_idle(&st);
        }
        if verify {
            let done: Vec<_> = VERIFY.lock().unwrap().drain(..).collect();
            for (t, src, c) in &done {
                verify_copy(t, src, c, "copy");
            }
            VERIFIED.lock().unwrap().extend(done);
        }
        Ok(())
    }

}

impl Drop for Queue {
    /// Ends the queue's submit thread, which waits for ops and holds only a weak reference. The lock: it may be between its
    /// last look at the reference count and the wait.
    fn drop(&mut self) {
        drop(self.deferred.st.lock().unwrap_or_else(|e| e.into_inner()));
        self.deferred.cv.notify_all();
    }
}

thread_local! {
    /// Encoders of application work begun on this thread (Sync::app/pass, full_barrier): the queue thread's
    /// chunk size (M4DX_QUEUE_CHUNK).
    static ENCODERS_HERE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn count_encoder() {
    ENCODERS_HERE.with(|c| c.set(c.get().wrapping_add(1)));
}

/// A new encoder of application work begins.
fn note_encoder(enc: &ProtocolObject<dyn MTL4CommandEncoder>) {
    count_encoder();
    // M4DX_TS_INLINE=1: timestamps deferred to the next encoder.
    crate::timestamps::at_encoder_start(enc);
}

/// M4DX_ENC_FOLD: work of `src` continued the open compute encoder instead of opening one. Counted for
/// M4DX_STATS (`cfold`), and as an encoder for the chunked commits (M4DX_QUEUE_CHUNK), so command buffers
/// are cut where they would be without the fold.
fn fold_noted(src: &'static str) {
    crate::stats::enc_fold(src);
    count_encoder();
}

fn encoders_here() -> u32 {
    ENCODERS_HERE.with(|c| c.get())
}

/// M4DX_QUEUE_THREADS: the first list of each chunk of a call (the first is 0), or None for one chunk.
/// About `queue_par_chunks` chunks per thread by stream size, cut only between two lists where no
/// render pass carries over: before a list that can't continue a pass (`may_adopt_carry`), after one
/// that ends with no pass open (`may_leave_pass`). Then the boundary is a plain list boundary of
/// `submit_now`, and only the barrier and discard state cross it (`ChunkIn`).
fn plan_chunks(streams: &[&[u8]]) -> Option<Vec<usize>> {
    let total: usize = streams.iter().map(|s| s.len()).sum();
    let target = (total / (crate::encode_pool::queue_threads() * crate::encode_pool::queue_par_chunks())).max(1);
    let merge = crate::timestamps::merge();
    let every = CutRules { ts_held: merge == crate::timestamps::Merge::Pass, ei_carry: ei_carry() };
    let mut starts = vec![0];
    let mut acc = 0;
    for (i, s) in streams.iter().enumerate() {
        // M4DX_TS_MERGE=auto: only boundaries with a timestamp between the draws join more than they do without it.
        let rules = if i > 0 && merge == crate::timestamps::Merge::Auto && stamp_between(streams[i - 1], s) { CutRules { ts_held: true, ei_carry: true } } else { every };
        if i > 0 && acc >= target && !may_adopt_carry(s, rules) && !may_leave_pass(streams[i - 1], rules) && !(clear_carry() && tail_wanted() && may_leave_clears(streams[i - 1])) {
            starts.push(i);
            acc = 0;
        }
        acc += s.len();
    }
    (starts.len() > 1).then_some(starts)
}

/// M4DX_QUEUE_THREADS: the state a chunk of a call starts from, handed on from the previous chunk's last
/// list as `submit_now` hands it from list to list: the barrier state (SyncTail, with tail_wanted) and
/// what discards made undefined (discard::Undef; the scan is the call's).
#[derive(Clone, PartialEq)]
struct ChunkIn {
    tail: Option<SyncTail>,
    undef: crate::discard::Undef,
}

/// What a chunk ends with: the next chunk's ChunkIn, and whether its last list left a render pass open
/// that the chunk had to end (`end_chunk_carry`; the plan avoids that, `may_leave_pass`).
struct ChunkOut {
    tail: Option<SyncTail>,
    undef: crate::discard::Undef,
    carried: bool,
}

/// M4DX_QUEUE_THREADS: ends the render pass a chunk's last list left open, as `submit_now` ends the last
/// one of a call. Before another chunk of the call (`!last`), which has no ExecuteCommandLists barrier
/// and can't continue the pass, what the list's barriers left pending (Sync::tail) is issued here as
/// the end-of-list barrier.
fn end_chunk_carry(k: Carry, ecl: &mut Option<crate::discard::Ecl>, cb: &ProtocolObject<dyn MTL4CommandBuffer>, last: bool) {
    let mut none = crate::discard::Ecl::default();
    let e = ecl.as_mut().unwrap_or(&mut none);
    let tail = if last { None } else { k.sync.tail() };
    k.end(&e.scan, u32::MAX, &mut e.undef);
    if let Some((after, before)) = tail {
        encode_tail_barrier(cb, after, before);
    }
}

/// M4DX_QUEUE_CHUNK / _US: the command buffer begun at `start` (encoders on this thread, time) holds
/// enough to commit it at the next list boundary.
fn chunk_due(start: (u32, std::time::Instant)) -> bool {
    let (enc, us) = crate::encode_pool::queue_chunk();
    let n = encoders_here().wrapping_sub(start.0);
    (enc != 0 && n >= enc) || (us != 0 && start.1.elapsed().as_micros() as u64 >= us)
}

/// What `plan_chunks` has to know about the switches that keep render passes open over more commands.
#[derive(Clone, Copy, Default)]
struct CutRules {
    /// M4DX_TS_MERGE=pass: a timestamp doesn't end a render pass.
    ts_held: bool,
    /// M4DX_EI_CARRY: a list may continue the previous one's pass with an ExecuteIndirect.
    ei_carry: bool,
}

/// `M4DX_EI_CARRY=1` (for measurements; M4DX_TS_MERGE=auto has its own rule and ignores it): a list whose first draw is an ExecuteIndirect may continue the previous list's render pass, by the
/// same rules as one that starts with a plain draw (Encoder::adopt_carry). Unreal 5 draws most of a scene with ExecuteIndirect.
/// Only with `joining_is_safe`.
fn ei_carry() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    crate::timestamps::merge() != crate::timestamps::Merge::Auto
        && (joined_test() || *V.get_or_init(|| std::env::var("M4DX_EI_CARRY").is_ok_and(|v| v.trim() == "1")) && joining_is_safe())
}

/// What the switches that keep render passes open for longer (M4DX_TS_MERGE=pass, M4DX_EI_CARRY=1) need: a split pass happens to hide waits
/// that are lost without these. Without M4DX_ECL_WIDE Artisan's recorded frames came out wrong in every run; without one of the others
/// more random programs lack an order (research/timestamp_pass.md, sync_fuzz_order_joined_needs). The unit tests turn on exactly this list (`Joined`).
const JOIN_NEEDS: [(&str, fn() -> bool); 5] =
    [("M4DX_ECL_WIDE", ecl_wide), ("M4DX_COPY_TAIL", copy_tail), ("M4DX_INPASS_SPLIT", inpass_split), ("M4DX_PASS_WAR", pass_war), ("M4DX_SYNC_CHAIN", sync_chain)];

/// All of JOIN_NEEDS is on. Says so once if not: the switches that asked are left off.
pub(crate) fn joining_is_safe() -> bool {
    let safe = JOIN_NEEDS.iter().all(|(_, on)| on());
    if !safe {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| eprintln!("m4dx: M4DX_TS_MERGE=pass or auto and M4DX_EI_CARRY need {}: left off", JOIN_NEEDS.map(|n| n.0).join(", ")));
    }
    safe
}

/// The unit tests' own way to turn both on for one thread (`Joined`).
#[cfg(test)]
pub(crate) fn joined_test() -> bool {
    JOINED.get()
}
#[cfg(not(test))]
#[inline(always)]
pub(crate) fn joined_test() -> bool {
    false
}
/// `joined_test` with M4DX_TS_MERGE=auto.
#[cfg(test)]
pub(crate) fn joined_auto() -> bool {
    JOINED_AUTO.get()
}
#[cfg(not(test))]
#[inline(always)]
pub(crate) fn joined_auto() -> bool {
    false
}

/// `M4DX_EI_HOIST=0` turns it off: the records of ExecuteIndirect draws that need the indirect_multi kernel (count buffer, root
/// arguments per command) are prepared together, before the render pass of the first one, instead of ending the pass at each
/// (Resident Evil 4: about 620 passes a frame).
fn ei_hoist() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("M4DX_EI_HOIST").map_or(true, |v| v != "0"))
}

/// Commands that write no buffer ExecuteIndirect could read: records after them may be prepared before them. A write by a
/// draw needs a buffer or global barrier before its result is an indirect argument, and those end the look-ahead.
/// Its own list, not clear_neutral: that one is about texture contents, a command that writes a buffer may join it.
fn ei_hoist_past(bytes: &[u8]) -> bool {
    let op = read_partial::<wire::m4dx_cmd_header>(bytes).op as u32;
    match op {
        wire::M4DX_OP_BARRIER => {
            let n = read_partial::<wire::m4dx_cmd_header>(bytes).size as usize;
            read_partial::<wire::m4dx_cmd_barrier>(&bytes[..n.min(bytes.len())]).texture != 0
        }
        _ => matches!(
            op,
            wire::M4DX_OP_NOP
                | wire::M4DX_OP_CLEAR_RTV
                | wire::M4DX_OP_CLEAR_DSV
                | wire::M4DX_OP_DISCARD
                | wire::M4DX_OP_DRAW
                | wire::M4DX_OP_DRAW_INDEXED
                | wire::M4DX_OP_SET_BLEND_FACTOR
                | wire::M4DX_OP_SET_DEPTH_BIAS
                | wire::M4DX_OP_SET_DESCRIPTOR_HEAPS
                | wire::M4DX_OP_SET_INDEX_BUFFER
                | wire::M4DX_OP_SET_PIPELINE
                | wire::M4DX_OP_SET_RENDER_TARGETS
                | wire::M4DX_OP_SET_ROOT_CONSTANTS
                | wire::M4DX_OP_SET_ROOT_DESCRIPTOR
                | wire::M4DX_OP_SET_ROOT_SIGNATURE
                | wire::M4DX_OP_SET_ROOT_TABLE
                | wire::M4DX_OP_SET_SCISSORS
                | wire::M4DX_OP_SET_STENCIL_REF
                | wire::M4DX_OP_SET_STENCIL_REFS
                | wire::M4DX_OP_SET_TOPOLOGY
                | wire::M4DX_OP_SET_VERTEX_BUFFERS
                | wire::M4DX_OP_SET_VIEWPORTS
        ),
    }
}

/// An ExecuteIndirect whose records are in the indirect_multi dispatches encoded before the current pass. The kernel's
/// arguments (`block`, upload memory) work as they are; the root arguments are filled in when the command is reached.
struct EiSlot {
    /// Bytes left in the list at its record.
    key: usize,
    /// Upload window it belongs to: worthless after a split.
    retire: u64,
    block: *mut u8,
    dst: u64,
    dst_buf: (Retained<ProtocolObject<dyn MTLBuffer>>, u64),
}

/// The indirect_multi kernel's MultiArgs (clear.rs).
#[allow(clippy::too_many_arguments)]
fn ei_block(va: [u64; 5], stride: u32, rec_w: u32, max: u32, zero: u32, draw: u32, counted: bool, rw: u32, patches: &[(u32, u32, u32)]) -> Vec<u8> {
    let mut a = Vec::with_capacity(200);
    for v in va {
        a.extend_from_slice(&v.to_le_bytes());
    }
    for v in [stride, rec_w, max, zero, draw, counted as u32, rw, patches.len() as u32] {
        a.extend_from_slice(&v.to_le_bytes());
    }
    for i in 0..8 {
        let (s, d, w) = patches.get(i).copied().unwrap_or((0, 0, 0));
        for v in [s, d, w, 0] {
            a.extend_from_slice(&v.to_le_bytes());
        }
    }
    a
}

/// The ExecuteIndirect record at the start of `bytes` draws (it doesn't dispatch).
fn indirect_draw(bytes: &[u8]) -> bool {
    let n = read_partial::<wire::m4dx_cmd_header>(bytes).size as usize;
    let c = read_partial::<wire::m4dx_cmd_execute_indirect>(&bytes[..n.min(bytes.len())]);
    c.kind == wire::M4DX_INDIRECT_DRAW || c.kind == wire::M4DX_INDIRECT_DRAW_INDEXED
}

/// `indirect_draw`, and the records are drawn as they are: no count buffer, no root arguments in them.
fn plain_indirect_draw(bytes: &[u8]) -> bool {
    let n = read_partial::<wire::m4dx_cmd_header>(bytes).size as usize;
    let c = read_partial::<wire::m4dx_cmd_execute_indirect>(&bytes[..n.min(bytes.len())]);
    indirect_draw(bytes) && c.count_buffer == 0 && c.npatch == 0
}

/// The record is an EndQuery(TIMESTAMP).
fn is_timestamp(rec: &[u8]) -> bool {
    read::<wire::m4dx_cmd_write_query>(rec).is_ok_and(|c| c.h.op as u32 == wire::M4DX_OP_WRITE_QUERY && c.kind == wire::M4DX_QUERY_TIMESTAMP)
}

/// A timestamp lies between the last draw (or other work) of list `prev` and the first of list `next`.
fn stamp_between(prev: &[u8], next: &[u8]) -> bool {
    /// Walks the records until `f` returns true.
    fn records(mut bytes: &[u8], mut f: impl FnMut(u32, &[u8]) -> bool) {
        while bytes.len() >= size_of::<wire::m4dx_cmd_header>() {
            let h: wire::m4dx_cmd_header = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const _) };
            let size = h.size as usize;
            if size < size_of::<wire::m4dx_cmd_header>() || size > bytes.len() || f(h.op as u32, &bytes[..size]) {
                return;
            }
            bytes = &bytes[size..];
        }
    }
    let quiet = |op: u32| clear_neutral(op) || op == wire::M4DX_OP_BARRIER;
    let (mut after, mut before) = (false, false);
    records(prev, |op, rec| {
        after = is_timestamp(rec) || after && quiet(op);
        false
    });
    records(next, |op, rec| {
        before |= is_timestamp(rec);
        before || !quiet(op)
    });
    after || before
}

/// The list may continue the previous list's open render pass (Interp::adopt_carry): a draw comes before
/// any command other than state and barriers (anything else ends a carried pass, encode_stream_carry).
fn may_adopt_carry(mut bytes: &[u8], rules: CutRules) -> bool {
    while bytes.len() >= size_of::<wire::m4dx_cmd_header>() {
        let h: wire::m4dx_cmd_header = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const _) };
        let size = h.size as usize;
        if size < size_of::<wire::m4dx_cmd_header>() || size > bytes.len() {
            return true;
        }
        let op = h.op as u32;
        if op == wire::M4DX_OP_DRAW || op == wire::M4DX_OP_DRAW_INDEXED || rules.ei_carry && op == wire::M4DX_OP_EXECUTE_INDIRECT && plain_indirect_draw(bytes) {
            return true;
        }
        if !(clear_neutral(op) || op == wire::M4DX_OP_BARRIER || rules.ts_held && is_timestamp(&bytes[..size])) {
            return false;
        }
        bytes = &bytes[size..];
    }
    false
}

/// The list may end with a render pass open (one the next list could continue, Carry): its last command
/// other than state, discards and barriers is a draw. Anything else (dispatch, copy, clear, query, ...)
/// ends or follows the pass, or keeps it from carrying (can_carry).
fn may_leave_pass(mut bytes: &[u8], rules: CutRules) -> bool {
    let mut draw = false;
    while bytes.len() >= size_of::<wire::m4dx_cmd_header>() {
        let h: wire::m4dx_cmd_header = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const _) };
        let size = h.size as usize;
        if size < size_of::<wire::m4dx_cmd_header>() || size > bytes.len() {
            return true;
        }
        let op = h.op as u32;
        if op == wire::M4DX_OP_DRAW || op == wire::M4DX_OP_DRAW_INDEXED || (rules.ts_held || rules.ei_carry) && op == wire::M4DX_OP_EXECUTE_INDIRECT && indirect_draw(bytes) {
            draw = true;
        } else if !(clear_neutral(op) || op == wire::M4DX_OP_BARRIER || rules.ts_held && is_timestamp(&bytes[..size])) {
            draw = false;
        }
        bytes = &bytes[size..];
    }
    draw
}

/// M4DX_CLEAR_FOLD=l: the list may end with clears pending (Interp::pending_clears), which go on to the next
/// list, so a chunk shouldn't start there: a full-view clear comes after the list's last draw, dispatch, copy
/// or other command that flushes clears (barriers may keep them).
fn may_leave_clears(mut bytes: &[u8]) -> bool {
    let mut pending = false;
    while bytes.len() >= size_of::<wire::m4dx_cmd_header>() {
        let h: wire::m4dx_cmd_header = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const _) };
        let size = h.size as usize;
        if size < size_of::<wire::m4dx_cmd_header>() || size > bytes.len() {
            return true;
        }
        let op = h.op as u32;
        if matches!(op, wire::M4DX_OP_CLEAR_RTV | wire::M4DX_OP_CLEAR_DSV) {
            pending = true;
        } else if op == wire::M4DX_OP_DRAW || op == wire::M4DX_OP_DRAW_INDEXED || !(clear_neutral(op) || op == wire::M4DX_OP_BARRIER) {
            pending = false;
        }
        bytes = &bytes[size..];
    }
    pending
}

/// One chunk of `Queue::submit_chunks` for a helper thread. The streams are the call's (owned by the
/// queue thread's op): only read while Queued -> Running -> Done, and the queue thread doesn't return
/// before it took every job back (Queued or Done).
struct ChunkJob {
    st: Mutex<ChunkState>,
    cv: std::sync::Condvar,
    lists: Vec<(usize, usize)>,
    window: (u64, u64),
    /// The predicted start state (the discard part with the call's scan in `ecl`).
    input: ChunkIn,
    ecl: Option<crate::discard::Ecl>,
    /// The call's last chunk.
    last: bool,
}

#[allow(clippy::type_complexity)]
enum ChunkState {
    Queued(EncodeContext),
    Running,
    /// With the chunk's M4DX_TS_MODE=cpu log (timestamps::spec_apply).
    /// And its M4DX_STATS counts, held until it is committed (stats::Held).
    Done(EncodeContext, Result<(Vec<Vec<Mtl<ProtocolObject<dyn MTL4CommandBuffer>>>>, Vec<String>, ChunkOut), &'static str>, Option<crate::timestamps::SpecLog>, crate::stats::Held),
    Taken,
}

// SAFETY: see ChunkJob; the context and the ended buffers are used by one thread at a time.
unsafe impl Send for ChunkJob {}
unsafe impl std::marker::Sync for ChunkJob {}

impl ChunkJob {
    fn run(&self) {
        let mut ctx = {
            let mut g = self.st.lock().unwrap_or_else(|e| e.into_inner());
            match std::mem::replace(&mut *g, ChunkState::Running) {
                ChunkState::Queued(c) => c,
                other => {
                    *g = other;
                    return;
                }
            }
        };
        let lists: Vec<&[u8]> = self.lists.iter().map(|&(p, n)| unsafe { std::slice::from_raw_parts(p as *const u8, n) }).collect();
        crate::timestamps::spec_begin();
        let (r, held) = crate::stats::timed_cpu(crate::stats::QUEUE_PAR_CHUNKS, crate::stats::QUEUE_PAR_CPU, || {
            crate::stats::hold_begin();
            let r = ctx.encode_lists(&lists, self.window, self.input.tail.clone(), self.ecl.clone(), self.last);
            (r, crate::stats::hold_take())
        });
        let ts = crate::timestamps::spec_take();
        *self.st.lock().unwrap_or_else(|e| e.into_inner()) = ChunkState::Done(ctx, r, ts, held);
        self.cv.notify_all();
    }
}

/// A compute encoder in `cb`, counted by source for M4DX_STATS (`cenc`).
fn new_cenc(cb: &ProtocolObject<dyn MTL4CommandBuffer>, src: &'static str) -> Option<Retained<ProtocolObject<dyn MTL4ComputeCommandEncoder>>> {
    crate::stats::enc_open(cb as *const _ as *const u8 as usize, src);
    crate::timestamps::work();
    cb.computeCommandEncoder()
}

/// M4DX_ECL_WIDE (on since 2026-12-26; `=0` for comparison): the ExecuteCommandLists barrier names every stage on both of its sides. Without it its two
/// barriers meet in the compute stages of an encoder that is mostly empty, and Metal doesn't combine barriers through a
/// stage without work: on an M2 Pro the next call's vertex shaders then don't wait for the calls before
/// (research/lost_waits.md, bench/relaybarrier.m). The same for the barrier at the end of a list encoded on its own
/// (`encode_tail_barrier`) and for the encoders around MetalFX's scaler (upscale.rs).
fn ecl_wide() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    joined_with("M4DX_ECL_WIDE").unwrap_or_else(|| *V.get_or_init(|| std::env::var("M4DX_ECL_WIDE").map_or(true, |v| v.trim() != "0")))
}

/// `M4DX_ONE_PRODUCER=1` (default off): a render pass ends with one producer barrier at most (Sync::end_handing).
fn one_producer() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("M4DX_ONE_PRODUCER").is_ok_and(|v| v == "1"))
}

/// `M4DX_COMPUTE_PRODUCER=1` (default off): every compute encoder of a list ends with a producer barrier for later vertex-side
/// work, and a draw takes no queue barrier for a deferred wait on dispatches only (Sync::draw, bench/vffence.m).
fn compute_producer() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("M4DX_COMPUTE_PRODUCER").is_ok_and(|v| v == "1")) && barrier_mode() == 0 && !Sync::full()
}

pub(crate) fn ecl_stages() -> MTLStages {
    if ecl_wide() { MTLStages::All } else { MTLStages::Dispatch | MTLStages::Blit }
}

/// The ExecuteCommandLists barrier encoder (see `Queue::ecl_barrier`), at the start of `cb`.
fn encode_ecl_barrier(cb: &ProtocolObject<dyn MTL4CommandBuffer>) -> Option<()> {
    let enc = new_cenc(cb, "ecl")?;
    let here = ecl_stages();
    enc.barrierAfterQueueStages_beforeStages_visibilityOptions(MTLStages::All, here, MTL4VisibilityOptions::Device);
    enc.barrierAfterStages_beforeQueueStages_visibilityOptions(here, MTLStages::All, MTL4VisibilityOptions::Device);
    enc.endEncoding();
    Some(())
}

thread_local! {
    /// M4DX_ENC_FOLD: the ExecuteCommandLists barrier encoder left open by `ecl_open` (command buffer, encoder)
    /// for the call's first list to continue (encode_stream_carry).
    static ECL_OPEN: std::cell::RefCell<Option<(usize, Retained<ProtocolObject<dyn MTL4ComputeCommandEncoder>>)>> = const { std::cell::RefCell::new(None) };
}

/// M4DX_ENC_FOLD: `encode_ecl_barrier` without its end. The encoder waits for all earlier work on the queue
/// (its consumer barrier, at its start) and stays open: the call's first list continues it with its first
/// dispatches, copies or UAV clears instead of opening a compute encoder of its own (an MTL4 compute-encoder
/// boundary costs 10-20 µs on Apple8, research/m3vm4_sync.md), or ends it before any other encoder. Its end
/// then makes all later work wait for it (the producer barrier, Interp::ecl_cenc), as the empty encoder's did.
fn ecl_open(cb: &ProtocolObject<dyn MTL4CommandBuffer>) -> Result<(), &'static str> {
    let enc = new_cenc(cb, "ecl").ok_or("no compute encoder")?;
    enc.barrierAfterQueueStages_beforeStages_visibilityOptions(MTLStages::All, ecl_stages(), MTL4VisibilityOptions::Device);
    let old = ECL_OPEN.with(|e| e.borrow_mut().replace((cb as *const _ as *const u8 as usize, enc)));
    debug_assert!(old.is_none());
    Ok(())
}

/// The encoder `ecl_open` left open in `cb`, if any (taken).
fn ecl_take(cb: &ProtocolObject<dyn MTL4CommandBuffer>) -> Option<Retained<ProtocolObject<dyn MTL4ComputeCommandEncoder>>> {
    let addr = cb as *const _ as *const u8 as usize;
    ECL_OPEN.with(|e| {
        let mut g = e.borrow_mut();
        if g.as_ref().is_some_and(|(c, _)| *c == addr) { g.take().map(|(_, e)| e) } else { None }
    })
}

/// Ends an `ecl_open` encoder no list took (none should be left; before `cb` ends).
fn ecl_close(cb: &ProtocolObject<dyn MTL4CommandBuffer>) {
    if let Some(enc) = ecl_take(cb) {
        enc.barrierAfterStages_beforeQueueStages_visibilityOptions(ecl_stages(), MTLStages::All, MTL4VisibilityOptions::Device);
        enc.endEncoding();
    }
}

/// The barrier at the end of a list (Sync::tail): an encoder that waits for earlier `after` stages and
/// makes later `before` stages wait for it, as the ExecuteCommandLists barrier does for everything.
fn encode_tail_barrier(cb: &ProtocolObject<dyn MTL4CommandBuffer>, after: MTLStages, before: MTLStages) {
    if barrier_mode() == 2 || Sync::full() {
        return;
    }
    let Some(enc) = new_cenc(cb, "tail") else { return };
    let e: &ProtocolObject<dyn MTL4CommandEncoder> = ProtocolObject::from_ref(&*enc);
    let vis = if barrier_mode() == 1 { MTL4VisibilityOptions::None } else { MTL4VisibilityOptions::Device };
    let here = MTLStages::Dispatch | MTLStages::Blit;
    crate::passlog::ev(|| format!("E {:x} {:x}", after.0, before.0));
    // M4DX_ECL_WIDE: names the later stages itself, instead of reaching them through this empty encoder.
    barrier("tail", e, after, if ecl_wide() { here | before } else { here });
    crate::stats::count(crate::stats::BARRIERS, 1);
    crate::stats::barrier_kind("tail_end", here.bits() as u64, before.bits() as u64);
    e.barrierAfterStages_beforeQueueStages_visibilityOptions(here, before, vis);
    enc.endEncoding();
}

/// Commits or collects the command buffers an encode produces.
pub(crate) trait Sink {
    /// (done, retire): timeline values for upload-memory reuse (see UploadRing::alloc).
    fn window(&self) -> (u64, u64);
    /// Ends `cur` and returns a new command buffer to continue in. With `wait`, everything before
    /// must have completed on the GPU first (SetPredication, emulated ExecuteIndirect); a sink that
    /// can't wait (encoding at Close) returns Err(DEFERRED).
    fn split(&mut self, cur: &ProtocolObject<dyn MTL4CommandBuffer>, wait: bool) -> Result<Retained<ProtocolObject<dyn MTL4CommandBuffer>>, &'static str>;
    /// Whether what is encoded is committed in any case, and in this order. If not, work that changes more than its command buffer
    /// (MetalFX's scaler moves its history on with every encode) must not be encoded: Err(DEFERRED).
    fn keeps(&self) -> bool;
}

pub(crate) const DEFERRED: &str = "deferred: the list waits for the GPU mid-stream";

/// M4DX_PARALLEL_ENCODE=1 encodes a submission's lists on scoped threads, one encode context each.
/// Off by default: on HZD (M2 Pro, ~5 lists per submit) the thread and cold-context costs outweigh
/// the gain (GPU busy 76% -> 50%). Encoding at Close (wire v20) gets the parallelism from the app's
/// own threads instead, with the same EncodeContext/CollectSink.
fn parallel_encode() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("M4DX_PARALLEL_ENCODE").is_ok_and(|v| v == "1"))
}

/// An ID3D12CommandAllocator for encoding at Close (wire v20): encoder, MTL4 command allocator and
/// upload arena. Lists are recorded from one allocator one at a time, so the lock is uncontended;
/// different allocators encode concurrently on the app's threads.
pub struct Allocator {
    ctx: Mutex<AllocCtx>,
    /// M4DX_ENCODE_ASYNC: lists of this allocator queued or encoding on the pool. Reset waits for 0.
    pending: Mutex<u32>,
    idle: std::sync::Condvar,
}

struct AllocCtx {
    enc: Encoder,
    alloc: Mtl<ProtocolObject<dyn MTL4CommandAllocator>>,
    up: UploadRing,
    /// Bumped by Reset. Arena chunks used in an earlier epoch are free: D3D12 guarantees the GPU is
    /// done with an allocator's lists before Reset. Used as UploadRing's (done, retire) window.
    epoch: u64,
}

// SAFETY: see EncodeContext; the Mutex serialises use.
unsafe impl Send for AllocCtx {}

/// The command buffers of one list encoded at Close. Committed at most once (MTL4 command buffers
/// are single-commit); a second submission of the list re-encodes from its stream.
pub struct Encoded {
    st: Mutex<EncState>,
    /// Signalled when a job leaves Running (M4DX_ENCODE_ASYNC).
    done: std::sync::Condvar,
    /// Keeps the allocator (its MTL4 allocator and arena) alive while the buffers may run.
    alloc: Arc<Allocator>,
}

enum EncState {
    /// M4DX_ENCODE_ASYNC: waiting for a pool thread (or the submit, which then encodes it itself):
    /// a copy of the stream and the pool ticket.
    Queued(Vec<u8>, u64),
    Running,
    /// `cbs` None: committed already, or the encode was deferred to submit (it waits for the GPU
    /// mid-stream), failed, or was cancelled. The submit then encodes the list from its stream.
    /// `log`: M4DX_PASSLOG lines of the list, written when it is committed.
    Done { cbs: Option<Vec<Mtl<ProtocolObject<dyn MTL4CommandBuffer>>>>, log: Vec<String> },
}

// SAFETY: the buffers are ended (immutable) and only taken once, under the Mutex.
unsafe impl Send for Encoded {}
unsafe impl std::marker::Sync for Encoded {}
unsafe impl std::marker::Sync for Allocator {}
unsafe impl Send for Allocator {}

/// M4DX_ENCODE_AT_SUBMIT=1 turns encoding at Close off (ALLOCATOR_CREATE fails, the PE side keeps 0).
/// `M4DX_QUERY_IN_PASS=0`: every occlusion Begin/EndQuery ends the render pass (the old path), for A/B runs.
fn no_query_in_pass() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_QUERY_IN_PASS").is_ok_and(|v| v == "0"))
}

pub fn encode_at_submit() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_ENCODE_AT_SUBMIT").is_ok_and(|v| v == "1") || crate::encode_pool::deferred_submit())
}

impl Allocator {
    pub fn create(device: &Arc<Device>) -> Option<Allocator> {
        let ctx = AllocCtx { enc: Encoder::create(device)?, alloc: Mtl(device.mtl.newCommandAllocator()?), up: UploadRing::default(), epoch: 1 };
        Some(Allocator { ctx: Mutex::new(ctx), pending: Mutex::new(0), idle: std::sync::Condvar::new() })
    }

    /// ID3D12CommandAllocator::Reset (the GPU is done with everything encoded here).
    pub fn reset(&self) {
        // M4DX_ENCODE_ASYNC: lists closed on this allocator may still be encoding (lists submitted
        // since were waited for by the submit, so these were never submitted).
        {
            let mut n = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            while *n > 0 {
                n = self.idle.wait(n).unwrap_or_else(|e| e.into_inner());
            }
        }
        let mut c = self.ctx.lock().unwrap_or_else(|e| e.into_inner());
        c.alloc.reset();
        c.epoch += 1;
        c.up.cur = None;
    }

    /// ID3D12GraphicsCommandList::Close: encodes the stream. Ok(None) = deferred (the list waits for
    /// the GPU mid-stream), encode it at submit.
    pub fn encode(self: &Arc<Self>, bytes: &[u8]) -> Result<Option<Arc<Encoded>>, &'static str> {
        let r = crate::stats::timed(crate::stats::ENCODE_CLOSE, || self.encode_now(bytes))?;
        Ok(r.map(|(cbs, log)| Arc::new(Encoded { st: Mutex::new(EncState::Done { cbs: Some(cbs), log }), done: std::sync::Condvar::new(), alloc: self.clone() })))
    }

    /// M4DX_ENCODE_ASYNC: Close copies the stream and queues it for the encode pool. The result is
    /// always a handle; a deferred or failed encode leaves it empty, and the submit encodes the list.
    pub fn encode_async(self: &Arc<Self>, bytes: &[u8]) -> Arc<Encoded> {
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        let copy = bytes.to_vec();
        crate::encode_pool::submit(|t| Arc::new(Encoded { st: Mutex::new(EncState::Queued(copy, t)), done: std::sync::Condvar::new(), alloc: self.clone() }))
    }

    fn job_done(&self) {
        let mut n = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        *n -= 1;
        if *n == 0 {
            self.idle.notify_all();
        }
    }

    /// Encodes the stream into ended command buffers (and the list's M4DX_PASSLOG lines); None = deferred.
    #[allow(clippy::type_complexity)]
    fn encode_now(&self, bytes: &[u8]) -> Result<Option<(Vec<Mtl<ProtocolObject<dyn MTL4CommandBuffer>>>, Vec<String>)>, &'static str> {
        let mut guard = self.ctx.lock().unwrap_or_else(|e| e.into_inner());
        let AllocCtx { enc, alloc, up, epoch } = &mut *guard;
        let window = (*epoch - 1, *epoch);
        let begin = || -> Result<Retained<ProtocolObject<dyn MTL4CommandBuffer>>, &'static str> {
            let cb = enc.device.mtl.newCommandBuffer().ok_or("no command buffer")?;
            cb.beginCommandBufferWithAllocator(alloc);
            crate::timestamps::begin(&cb);
            crate::faultlog::cb_begin(&cb);
            Ok(cb)
        };
        let mut sink = CollectSink { begin: &begin, window, out: Vec::new() };
        match enc.encode_stream(up, &mut sink, begin()?, bytes) {
            Ok(last) => {
                crate::timestamps::end(&last);
                sink.out.push(Mtl(last));
                crate::stats::count(crate::stats::ENCODED_AT_CLOSE, 1);
                Ok(Some((sink.out, crate::passlog::take())))
            }
            Err(e) if e == DEFERRED => {
                crate::passlog::take();
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}

impl Encoded {
    /// The command buffers for their one commit (and the list's M4DX_PASSLOG lines), or None once
    /// committed (or deferred/failed). Waits for a queued encode.
    #[allow(clippy::type_complexity)]
    fn take(&self) -> Option<(Vec<Mtl<ProtocolObject<dyn MTL4CommandBuffer>>>, Vec<String>)> {
        self.wait();
        match &mut *self.st.lock().unwrap_or_else(|e| e.into_inner()) {
            EncState::Done { cbs, log } => cbs.take().map(|c| (c, std::mem::take(log))),
            _ => None,
        }
    }

    /// M4DX_ENCODE_ASYNC: returns once the encode has finished. A job no pool thread has started yet
    /// is encoded here, on the caller's thread.
    pub fn wait(&self) {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match &*st {
                EncState::Done { .. } => return,
                EncState::Queued(..) => {
                    drop(st);
                    self.run();
                    st = self.st.lock().unwrap_or_else(|e| e.into_inner());
                }
                EncState::Running => st = self.done.wait(st).unwrap_or_else(|e| e.into_inner()),
            }
        }
    }

    /// Runs a queued encode (pool thread, or the submit through `wait`). No-op if another thread took it.
    pub(crate) fn run(&self) {
        let (bytes, ticket) = {
            let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
            match std::mem::replace(&mut *st, EncState::Running) {
                EncState::Queued(b, t) => (b, t),
                other => {
                    *st = other;
                    return;
                }
            }
        };
        let r = objc2::rc::autoreleasepool(|_| crate::stats::timed(crate::stats::ENCODE_ASYNC, || self.alloc.encode_now(&bytes)));
        let (cbs, log) = match r {
            Ok(Some((cbs, log))) => (Some(cbs), log),
            Ok(None) => (None, Vec::new()),
            Err(e) => {
                eprintln!("m4dx: list_encode: {e} (the list is encoded at submit)");
                (None, Vec::new())
            }
        };
        *self.st.lock().unwrap_or_else(|e| e.into_inner()) = EncState::Done { cbs, log };
        self.done.notify_all();
        self.alloc.job_done();
        crate::encode_pool::finished(ticket);
    }

    /// The list was reset or destroyed: drop an encode no thread has started (it can't be submitted any more).
    pub fn cancel(&self) {
        let ticket = {
            let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
            let EncState::Queued(_, t) = &*st else { return };
            let t = *t;
            *st = EncState::Done { cbs: None, log: Vec::new() };
            t
        };
        self.done.notify_all();
        self.alloc.job_done();
        crate::encode_pool::finished(ticket);
    }
}

/// What one command list is encoded with: argument table, command allocator and upload memory.
/// Submit keeps a pool of them for parallel encoding; with encoding at Close (wire v20) each one
/// belongs to an ID3D12CommandAllocator.
pub struct EncodeContext {
    enc: Encoder,
    alloc: Mtl<ProtocolObject<dyn MTL4CommandAllocator>>,
    up: UploadRing,
}

// SAFETY: Metal objects are thread-safe to use from another thread when not used concurrently;
// a context is only ever used by one thread at a time (taken out of the queue's pool while encoding).
unsafe impl Send for EncodeContext {}

impl EncodeContext {
    pub fn create(device: &Arc<Device>) -> Option<EncodeContext> {
        Some(EncodeContext { enc: Encoder::create(device)?, alloc: Mtl(device.mtl.newCommandAllocator()?), up: UploadRing::default() })
    }

    /// Encodes one stream into ended command buffers from this context's allocator (reset first:
    /// the caller guarantees the GPU is done with everything encoded here before).
    pub fn encode(&mut self, bytes: &[u8], window: (u64, u64)) -> Result<Vec<Mtl<ProtocolObject<dyn MTL4CommandBuffer>>>, &'static str> {
        let EncodeContext { enc, alloc, up } = self;
        alloc.reset();
        let begin = || -> Result<Retained<ProtocolObject<dyn MTL4CommandBuffer>>, &'static str> {
            let cb = enc.device.mtl.newCommandBuffer().ok_or("no command buffer")?;
            cb.beginCommandBufferWithAllocator(alloc);
            crate::timestamps::begin(&cb);
            crate::faultlog::cb_begin(&cb);
            Ok(cb)
        };
        let mut sink = CollectSink { begin: &begin, window, out: Vec::new() };
        let last = enc.encode_stream(up, &mut sink, begin()?, bytes)?;
        crate::timestamps::end(&last);
        sink.out.push(Mtl(last));
        Ok(sink.out)
    }
}

impl EncodeContext {
    /// M4DX_QUEUE_THREADS: consecutive lists of one call into ended command buffers, with render passes
    /// carried between them as on the queue thread (`Queue::encode_chunk_here`), in groups to commit one
    /// by one (cut where the queue thread would commit, `chunk_due`); and their M4DX_PASSLOG lines.
    #[allow(clippy::type_complexity)]
    fn encode_lists(
        &mut self,
        lists: &[&[u8]],
        window: (u64, u64),
        mut tail: Option<SyncTail>,
        mut ecl: Option<crate::discard::Ecl>,
        last: bool,
    ) -> Result<(Vec<Vec<Mtl<ProtocolObject<dyn MTL4CommandBuffer>>>>, Vec<String>, ChunkOut), &'static str> {
        let EncodeContext { enc, alloc, up } = self;
        alloc.reset();
        let begin = || -> Result<Retained<ProtocolObject<dyn MTL4CommandBuffer>>, &'static str> {
            let cb = enc.device.mtl.newCommandBuffer().ok_or("no command buffer")?;
            cb.beginCommandBufferWithAllocator(alloc);
            crate::timestamps::begin(&cb);
            crate::faultlog::cb_begin(&cb);
            Ok(cb)
        };
        let mut sink = CollectSink { begin: &begin, window, out: Vec::new() };
        let mut log = Vec::new();
        let mut groups = Vec::new();
        let mut cur = begin()?;
        let tailed = tail.is_some();
        let mut carry: Option<Carry> = None;
        let mut group_start = (encoders_here(), std::time::Instant::now());
        let mut clears: Vec<PendingClear> = Vec::new();
        for (i, bytes) in lists.iter().enumerate() {
            let cl = (tailed && clear_carry()).then_some((&mut clears, i + 1 < lists.len()));
            match enc.encode_stream_carry(up, &mut sink, cur, bytes, Some(&mut carry), tailed.then_some(&mut tail), ecl.as_mut(), cl) {
                Ok(c) => cur = c,
                Err(e) => {
                    // The queue thread encodes the chunk again (DEFERRED) or gives up: drop this attempt's lines.
                    crate::passlog::take();
                    return Err(e);
                }
            }
            if crate::passlog::on() {
                log.push("L p".to_string());
                log.extend(crate::passlog::take());
            }
            // As on the queue thread (M4DX_QUEUE_CHUNK): a commit of its own at a list boundary.
            if carry.is_none() && clears.is_empty() && i + 1 < lists.len() && chunk_due(group_start) {
                crate::timestamps::end(&cur);
                sink.out.push(Mtl(cur));
                groups.push(std::mem::take(&mut sink.out));
                cur = begin()?;
                group_start = (encoders_here(), std::time::Instant::now());
            }
        }
        let carried = match carry.take() {
            Some(k) => {
                end_chunk_carry(k, &mut ecl, &cur, last);
                log.extend(crate::passlog::take());
                !last
            }
            None => false,
        };
        if crate::passlog::on() {
            log.push("U p".to_string());
        }
        crate::timestamps::end(&cur);
        sink.out.push(Mtl(cur));
        groups.push(sink.out);
        Ok((groups, log, ChunkOut { tail, undef: ecl.map(|e| e.undef).unwrap_or_default(), carried }))
    }
}

/// Close-time / parallel encoding: splits end the command buffer and collect it for a later commit.
struct CollectSink<'a> {
    begin: &'a dyn Fn() -> Result<Retained<ProtocolObject<dyn MTL4CommandBuffer>>, &'static str>,
    window: (u64, u64),
    out: Vec<Mtl<ProtocolObject<dyn MTL4CommandBuffer>>>,
}

#[cfg(test)]
thread_local! {
    /// A test on this thread that only looks at what is encoded: the scaler too.
    static ENCODE_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl Sink for CollectSink<'_> {
    fn window(&self) -> (u64, u64) {
        self.window
    }
    fn split(&mut self, cur: &ProtocolObject<dyn MTL4CommandBuffer>, wait: bool) -> Result<Retained<ProtocolObject<dyn MTL4CommandBuffer>>, &'static str> {
        if wait {
            return Err(DEFERRED);
        }
        crate::timestamps::end(&cur);
        let r = unsafe { Retained::retain(cur as *const _ as *mut ProtocolObject<dyn MTL4CommandBuffer>) }.ok_or("retain")?;
        self.out.push(Mtl(r));
        (self.begin)()
    }
    fn keeps(&self) -> bool {
        #[cfg(test)]
        return ENCODE_ONLY.get();
        #[cfg(not(test))]
        false
    }
}

/// Submit-time encoding: splits commit at once.
struct QueueSink<'a> {
    q: &'a Queue,
    st: &'a mut QueueState,
}

impl Sink for QueueSink<'_> {
    fn keeps(&self) -> bool {
        true
    }
    fn window(&self) -> (u64, u64) {
        (self.st.tl.value(), self.st.next_value + 1)
    }
    fn split(&mut self, cur: &ProtocolObject<dyn MTL4CommandBuffer>, wait: bool) -> Result<Retained<ProtocolObject<dyn MTL4CommandBuffer>>, &'static str> {
        self.q.end_and_commit(self.st, cur);
        if wait {
            self.q.wait_idle(self.st);
        }
        self.q.begin(self.st).ok_or("no command buffer")
    }
}

/// Translates recorded command streams into Metal. Owns the argument table it binds, so encoders
/// on different threads don't share mutable state.
pub struct Encoder {
    pub device: Arc<Device>,
    table: Mtl<ProtocolObject<dyn MTL4ArgumentTable>>,
    /// What `table` holds per slot (address, attribute stride or NO_STRIDE; UNKNOWN when not known):
    /// every write to it goes through `tset`/`tset_stride`, so M4DX_TABLE_DIET can leave out rewrites
    /// of the value a slot already holds. Atomics only to keep `Encoder` Sync; one thread uses it.
    tab: [AtomicU64; TABLE_SLOTS],
    tab_stride: [AtomicU64; TABLE_SLOTS],
}

/// Buffer slots of the argument table (MTL4ArgumentTableDescriptor maxBufferBindCount).
const TABLE_SLOTS: usize = 31;
const UNKNOWN: u64 = u64::MAX;
const NO_STRIDE: u64 = u64::MAX;

/// M4DX_STATE_DIET (default on; `=0` turns it off): render state the open render encoder already has
/// (pipeline, depth-stencil, raster, depth bias, blend colour, stencil reference, viewports, scissors) is
/// not set again (research/metal_call_diet.md). Off, prepare_draw makes every call.
pub(crate) fn state_diet() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_STATE_DIET").map_or(true, |v| v != "0"))
}

/// M4DX_TABLE_DIET (default on; `=0` turns it off): argument-table writes of the value a slot already holds and
/// re-binding the table to an encoder it is bound to are left out (research/metal_call_diet.md). Metal reads the
/// table's contents at each draw and dispatch, so a table bound once per encoder sees every later write.
pub(crate) fn table_diet() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_TABLE_DIET").map_or(true, |v| v != "0"))
}

/// M4DX_BIND_DIET=1 (opt-in, on top of M4DX_TABLE_DIET): setting the compute pipeline a compute encoder has already, and
/// root-argument uploads of the bytes the previous upload in the same command buffer had, are left out
/// (research/metal_call_diet.md).
pub(crate) fn bind_diet() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_BIND_DIET").is_ok_and(|v| v == "1"))
}

impl Encoder {
    pub fn create(device: &Arc<Device>) -> Option<Encoder> {
        let td = MTL4ArgumentTableDescriptor::new();
        td.setMaxBufferBindCount(31);
        td.setSupportAttributeStrides(true);
        let table = device.mtl.newArgumentTableWithDescriptor_error(&td).ok()?;
        Some(Encoder {
            device: device.clone(),
            table: Mtl(table),
            tab: [const { AtomicU64::new(UNKNOWN) }; TABLE_SLOTS],
            tab_stride: [const { AtomicU64::new(NO_STRIDE) }; TABLE_SLOTS],
        })
    }

    /// Writes argument-table slot `i` (and its mirror, `tab`).
    fn tset(&self, addr: u64, i: usize) {
        self.tab[i].store(addr, Relaxed);
        self.tab_stride[i].store(NO_STRIDE, Relaxed);
        #[cfg(test)]
        tests::TABLE_WRITES.with(|w| w.borrow_mut().push((i, addr, NO_STRIDE)));
        unsafe { self.table.setAddress_atIndex(addr, i) };
    }

    /// `tset` that leaves out a write of the value the slot holds (M4DX_TABLE_DIET). True if it held it.
    fn tset_diet(&self, addr: u64, i: usize) -> bool {
        let same = self.tab[i].load(Relaxed) == addr && self.tab_stride[i].load(Relaxed) == NO_STRIDE;
        if !(same && table_diet()) {
            self.tset(addr, i);
        }
        same
    }

    /// A vertex-buffer slot with its attribute stride; leaves out a write of what it holds (M4DX_TABLE_DIET).
    fn tset_stride_diet(&self, addr: u64, stride: u64, i: usize) -> bool {
        let same = self.tab[i].load(Relaxed) == addr && self.tab_stride[i].load(Relaxed) == stride;
        if !(same && table_diet()) {
            self.tab[i].store(addr, Relaxed);
            self.tab_stride[i].store(stride, Relaxed);
            #[cfg(test)]
            tests::TABLE_WRITES.with(|w| w.borrow_mut().push((i, addr, stride)));
            unsafe { self.table.setAddress_attributeStride_atIndex(addr, stride as _, i) };
        }
        same
    }

    /// Slot `i` was written behind `tset`'s back (QueryOps holds the same table).
    fn tab_forget(&self, i: usize) {
        self.tab[i].store(UNKNOWN, Relaxed);
    }

    /// Encodes one command list into `cur`. Returns the command buffer to continue in: SetPredication
    /// commits what came before and starts a new one.
    pub(crate) fn encode_stream(
        &self,
        up: &mut UploadRing,
        sink: &mut dyn Sink,
        cur: Retained<ProtocolObject<dyn MTL4CommandBuffer>>,
        bytes: &[u8],
    ) -> Result<Retained<ProtocolObject<dyn MTL4CommandBuffer>>, &'static str> {
        self.encode_stream_carry(up, sink, cur, bytes, None, None, None, None)
    }

    /// `encode_stream`; with `carry` (M4DX_ENCODE_ASYNC=queue, consecutive lists of one call in one command
    /// buffer) the list may continue the render pass the previous list left open there, and may leave its
    /// own last pass open for the next list (`Carry`). With `tail` (same mode, tail_wanted) the list
    /// starts from the barrier state the previous list ended with and leaves its own (`SyncTail`). With
    /// `ecl` the discard state (`discard::Ecl`) comes from the previous list of the call and goes on to
    /// the next; without, it covers this list only.
    pub(crate) fn encode_stream_carry(
        &self,
        up: &mut UploadRing,
        sink: &mut dyn Sink,
        mut cur: Retained<ProtocolObject<dyn MTL4CommandBuffer>>,
        mut bytes: &[u8],
        mut carry: Option<&mut Option<Carry>>,
        mut tail: Option<&mut Option<SyncTail>>,
        mut ecl: Option<&mut crate::discard::Ecl>,
        mut clears: Option<(&mut Vec<PendingClear>, bool)>,
    ) -> Result<Retained<ProtocolObject<dyn MTL4CommandBuffer>>, &'static str> {
        let mut it = Interp::default();
        // The previous list may have ended with a QueryOps write of slot 0 (`tab0_clobbered` is per list).
        self.tab_forget(0);
        it.carry = carry.as_mut().and_then(|c| c.take());
        // M4DX_CLEAR_FOLD=l: clears the previous list of the call left pending, as if recorded at this list's
        // start (its first command that isn't clear-neutral flushes them, or its first pass takes them over).
        if let Some((c, _)) = clears.as_mut() {
            it.pending_clears = std::mem::take(*c);
        }
        if let Some(t) = tail.as_mut().and_then(|t| t.take()) {
            it.sync.adopt_tail(t);
        }
        // M4DX_ENC_FOLD: the ExecuteCommandLists barrier encoder (ecl_open) is this list's open compute encoder;
        // its end passes the wait for all earlier work on to everything after it, as encode_ecl_barrier's.
        if let Some(e) = ecl_take(&cur) {
            it.sync.producer |= MTLStages::All;
            it.sync.qcov_all(ProtocolObject::from_ref(&*e));
            it.cenc = Some(e);
            it.ecl_cenc = true;
            it.pl_cops = 0;
            it.ctab_bound = false;
            it.cpso = None;
        }
        // M4DX_RR_NARROW: lists encoded in order on the queue thread, with the carried barrier state.
        it.sync.rr = tail.is_some() && crate::uavres::rr_narrow() && list_carry() && narrow_stages() && barrier_mode() == 0 && !Sync::full() && !list_sync_full();
        let base = match ecl.as_deref_mut() {
            Some(e) => {
                it.undef = std::mem::take(&mut e.undef);
                it.scan = std::mem::take(&mut e.scan);
                e.base
            }
            None => {
                it.scan = crate::discard::Scan::build(&[bytes]);
                0
            }
        };
        let mut index = 0u32;
        up.cur = None;
        let (mut done, mut retire) = sink.window();
        up.scalers.retain(|(_, r)| *r > done);
        // Very long command lists (vkd3d's 65536-resolve torture test) can outlast the GPU
        // watchdog in one command buffer (MTL4CommandQueueError timeout): split them between encoders.
        const RECORDS_PER_CB: u32 = 8192;
        let mut records = 0u32;
        // M4DX_STATS=2 (or M4DX_STATS_OPS=1): CPU time per opcode, from one record's start to the next.
        let timing = crate::stats::ops_enabled();
        let mut op_start: Option<(u32, std::time::Instant)> = None;
        // ExecuteIndirect draws prepared ahead (M4DX_EI_HOIST), in stream order.
        let mut ei_slots: std::collections::VecDeque<EiSlot> = Default::default();
        while bytes.len() >= size_of::<wire::m4dx_cmd_header>() {
            if timing {
                let now = std::time::Instant::now();
                if let Some((op, t)) = op_start {
                    crate::stats::op_time(op, (now - t).as_nanos() as u64);
                }
                let mut op = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const wire::m4dx_cmd_header) }.op as u32;
                // Queries by kind (timestamp / occlusion begin-end / ...): different costs and meaning.
                if op == wire::M4DX_OP_WRITE_QUERY && bytes.len() >= size_of::<wire::m4dx_cmd_write_query>() {
                    let q: wire::m4dx_cmd_write_query = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const _) };
                    op = crate::stats::OP_QUERY_KIND + q.kind.min(15);
                }
                op_start = Some((op, now));
            }
            records += 1;
            it.pos = base + index;
            #[cfg(test)]
            sync_fuzz::at(it.pos);
            index += 1;
            // The record is an EndQuery(TIMESTAMP) that ended the previous list's carried render pass
            // (stats::TS_AT_CARRY; with M4DX_TS_INLINE the pass stays open until the stamp is in it).
            let mut ts_carried = false;
            if it.carry.is_some() {
                let op = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const wire::m4dx_cmd_header) }.op as u32;
                let ts = op == wire::M4DX_OP_WRITE_QUERY
                    && bytes.len() >= size_of::<wire::m4dx_cmd_write_query>()
                    && unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const wire::m4dx_cmd_write_query) }.kind == wire::M4DX_QUERY_TIMESTAMP;
                // Only state, barriers and draws keep the previous list's pass open (draws: prepare_draw);
                // with M4DX_TS_INLINE, a timestamp until it is written into the pass (M4DX_OP_WRITE_QUERY).
                let ts_inline = ts && crate::timestamps::inline() && it.pending_clears.is_empty();
                // M4DX_EI_CARRY: also an ExecuteIndirect of draws that goes straight into the pass (no count buffer or root
                // arguments to rewrite, no emulated pipeline: those open an encoder first).
                let ei = op == wire::M4DX_OP_EXECUTE_INDIRECT
                    && (ei_carry() || it.carry.as_ref().is_some_and(|k| k.stamped) && crate::timestamps::merge() == crate::timestamps::Merge::Auto)
                    && it.pending_clears.is_empty()
                    && plain_indirect_draw(bytes)
                    && it.pipeline.as_ref().is_some_and(|p| p.emu.is_none());
                if records >= RECORDS_PER_CB || !(clear_neutral(op) || op == wire::M4DX_OP_BARRIER || ts_inline || ei) {
                    ts_carried = ts;
                    it.end_carry();
                }
            }
            if records >= RECORDS_PER_CB && it.enc.is_none() {
                it.end_compute();
                self.flush_clears(&cur, &mut it);
                cur = sink.split(&cur, false)?;
                (done, retire) = sink.window();
                it.hold_counters(up, retire);
                records = 0;
            }
            let h: wire::m4dx_cmd_header = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const _) };
            let size = h.size as usize;
            if size < size_of::<wire::m4dx_cmd_header>() || size > bytes.len() {
                return Err("corrupt command stream");
            }
            let rec = &bytes[..size];
            // Predicated commands D3D12 skips while the predicate holds.
            if it.predicate_skip && h.flags as u32 & wire::M4DX_CMD_UNPREDICATED == 0 && predicated(h.op as u32) {
                bytes = &bytes[size..];
                continue;
            }
            let cb: &ProtocolObject<dyn MTL4CommandBuffer> = &cur;
            let mut predicate: Option<(*const u64, u32)> = None;
            // ExecuteIndirect with an emulated (mesh) pipeline: (records in upload memory, count,
            // stride, kind), drawn one by one after a GPU round trip.
            let mut emu_indirect: Option<(*const u32, u64, u32, u64, u32)> = None;
            // Its per-command root arguments, if the signature sets any: (upload memory, gpu address, stride) of the
            // copies the indirect_multi kernel made, and the patched parts of one.
            let mut emu_roots: Option<(*const u8, u64, u64, Vec<(u32, u32, u32)>)> = None;
            it.op = h.op as u32;
            if !it.pending_clears.is_empty() && !clear_neutral(h.op as u32) {
                let keep = h.op as u32 == wire::M4DX_OP_BARRIER && {
                    let b = read::<wire::m4dx_cmd_barrier>(rec)?;
                    b.texture != 0 && !it.pending_clears.iter().any(|p| p.texture() == b.texture)
                } || (matches!(h.op as u32, wire::M4DX_OP_CLEAR_RTV | wire::M4DX_OP_CLEAR_DSV) && defer_clears());
                // (M4DX_CLEAR_FOLD's first version also kept clears pending across ExecuteIndirect draws, so the
                // pass they open took them over. Only with `=1` did that happen at all on Returnal (clears handed
                // on from the previous list, folded into its ExecuteIndirect G-buffer and depth passes), and
                // only `=1` hitched on the live M2 Pro, so ExecuteIndirect flushes pending clears again.)
                if !keep {
                    self.flush_clears(cb, &mut it);
                }
            }
            match h.op as u32 {
                wire::M4DX_OP_SET_PREDICATION => {
                    let c = read::<wire::m4dx_cmd_set_predication>(rec)?;
                    it.end_encoder();
                    it.predicate_skip = false;
                    if c.buffer != 0 {
                        let Some(b) = (unsafe { handles::buffer(c.buffer) }) else { return Err("bad predication buffer") };
                        // The predicate is GPU data: copy it out, run everything so far, then read it.
                        let (cpu, _) = up.alloc(&self.device, 8, done, retire).ok_or("upload ring")?;
                        let (chunk, off) = up.last();
                        let enc = new_cenc(cb, "pred").ok_or("no compute encoder")?;
                        it.sync.internal(ProtocolObject::from_ref(&*enc));
                        unsafe { enc.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(&b.mtl, c.offset as _, &chunk, off as _, 8) };
                        enc.endEncoding();
                        predicate = Some((cpu as *const u64, c.op));
                    }
                }
                wire::M4DX_OP_CLEAR_RTV => {
                    it.end_encoder();
                    let c = read::<wire::m4dx_cmd_clear_rtv>(rec)?;
                    if c.has_rect != 0 {
                        self.flush_clears(cb, &mut it);
                    }
                    if c.has_rect == 0 && defer_clears() {
                        it.pending_clears.retain(|p| !matches!(p, PendingClear::Rtv(o) if o.texture == c.texture && o.mip == c.mip && o.slice == c.slice));
                        it.pending_clears.push(PendingClear::Rtv(c));
                    } else if c.has_rect != 0 {
                        self.encode_clear_rect(cb, &mut it.sync, up, done, retire, Some(&c), None)?;
                    } else {
                        self.encode_clear_rtv(cb, &mut it.sync, &c);
                    }
                }
                wire::M4DX_OP_SET_RENDER_TARGETS => {
                    let c = read::<wire::m4dx_cmd_set_render_targets>(rec)?;
                    // Rebinding the views of the open pass keeps it (a split stores and reloads every
                    // attachment: HZD's G-buffer, 6 full-res attachments). Not with a read-only DSV,
                    // which may be sampled. A barrier on one of its attachments after this ends the
                    // pass (`rebound`): #134 merged such a case and a draw sampled its own attachment.
                    let keep = same_rts()
                        && it.enc.is_some()
                        && c.has_depth & 6 == 0
                        && it.rts.as_ref().is_some_and(|r| same_views(r, &c));
                    if keep {
                        it.rebound = true;
                        crate::passlog::ev(|| "k rts".to_string());
                    } else {
                        it.end_encoder();
                        it.rts = Some(c);
                        it.self_targets.views = None;
                    }
                }
                wire::M4DX_OP_SET_PIPELINE => {
                    let c = read::<wire::m4dx_cmd_set_handle>(rec)?;
                    // One D3D12 slot holds either kind; the other kind's state is kept (D3D12 rule).
                    if let Some(cp) = unsafe { handles::compute_pipeline(c.handle) } {
                        it.compute = Some(cp);
                    } else {
                        let p = unsafe { handles::pipeline(c.handle) };
                        // Binding a different pipeline loads its rasterizer depth bias into the
                        // depth-bias state (rebinding the same one keeps an RSSetDepthBias value),
                        // as native drivers do (vkd3d-proton test_dynamic_depth_bias).
                        if let Some(np) = &p {
                            if !it.pipeline.as_ref().is_some_and(|o| Arc::ptr_eq(o, np)) {
                                it.depth_bias = np.depth_bias;
                            }
                        }
                        it.pipeline = p;
                    }
                }
                wire::M4DX_OP_SO_SET_TARGETS => {
                    let c = read::<wire::m4dx_cmd_so_targets>(rec)?;
                    for i in 0..c.count.min(4) as usize {
                        if let Some(v) = it.so.get_mut(c.start as usize + i) {
                            *v = c.views[i];
                        }
                    }
                }
                wire::M4DX_OP_SET_VIEWPORTS => {
                    it.record_viewports(read::<wire::m4dx_cmd_set_viewports>(rec)?);
                }
                wire::M4DX_OP_SET_SCISSORS => {
                    it.record_scissors(read::<wire::m4dx_cmd_set_scissors>(rec)?);
                }
                wire::M4DX_OP_SET_TOPOLOGY => it.topology = read::<wire::m4dx_cmd_set_u32>(rec)?.value,
                wire::M4DX_OP_SET_VERTEX_BUFFERS => {
                    set_vertex_buffers(&mut it.vbs, rec)?;
                }
                wire::M4DX_OP_DRAW => {
                    let c = read::<wire::m4dx_cmd_draw>(rec)?;
                    it.so_draw = (c.vertex_count, c.instance_count);
                    if self.prepare_draw(cb, &mut it, up, done, retire) {
                        if let Some(emu) = it.pipeline.as_ref().and_then(|p| p.emu) {
                            self.emu_draw(cb, &mut it, up, done, retire, emu, None, c.vertex_count, c.instance_count, c.start_vertex, c.start_instance)?;
                            bytes = &bytes[size..];
                            continue;
                        }
                        it.pstats_draw(c.vertex_count, c.instance_count);
                        self.bind_draw_params(&mut it, up, done, retire, [c.vertex_count, c.instance_count, c.start_vertex, c.start_instance, 0], 0);
                        let enc = it.enc.as_ref().unwrap();
                        let t = crate::stats::ops_enabled().then(std::time::Instant::now);
                        crate::calls::n(crate::calls::K::Draw, 1);
                        unsafe {
                            enc.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                                it.prim(), c.start_vertex as _, c.vertex_count as _, c.instance_count as _, c.start_instance as _,
                            )
                        };
                        crate::stats::lap(t, crate::stats::OP_DRAW_CALL);
                    }
                }
                wire::M4DX_OP_DRAW_INDEXED => {
                    let mut c = read::<wire::m4dx_cmd_draw_indexed>(rec)?;
                    let mut ib = it.ib;
                    if ib.gpu_va == 0 && c.index_count != 0 {
                        // No index buffer (NULL view or address): every index reads as 0, like
                        // the native drivers vkd3d-proton tests against.
                        let n = c.index_count as u64 * 4;
                        if let Some((cpu, gpu)) = up.alloc(&self.device, n, done, retire) {
                            unsafe { std::ptr::write_bytes(cpu, 0, n as usize) };
                            ib = wire::m4dx_cmd_set_index_buffer { gpu_va: gpu, size: n as _, format: 42, ..ib };
                            c.start_index = 0;
                        }
                    }
                    if ib.gpu_va != 0 && c.index_count != 0 {
                        if let Some(mode) = strip_cut_rewrite(&it, &ib) {
                            if let Some(nib) = self.rewrite_strip_indices(cb, &mut it, up, done, retire, &ib, c.start_index, c.index_count, mode)? {
                                ib = nib;
                                c.start_index = 0;
                            }
                        }
                    }
                    it.so_draw = (c.index_count, c.instance_count);
                    if ib.gpu_va != 0 && self.prepare_draw(cb, &mut it, up, done, retire) {
                        if let Some(emu) = it.pipeline.as_ref().and_then(|p| p.emu) {
                            let indexed = Some((index_is_32(ib.format), ib.gpu_va, c.start_index, c.base_vertex as i32));
                            self.emu_draw(cb, &mut it, up, done, retire, emu, indexed, c.index_count, c.instance_count, 0, c.start_instance)?;
                            bytes = &bytes[size..];
                            continue;
                        }
                        it.pstats_draw(c.index_count, c.instance_count);
                        let (ty, isz) = if !index_is_32(ib.format) { (MTLIndexType::UInt16, 2u64) } else { (MTLIndexType::UInt32, 4u64) };
                        self.bind_draw_params(
                            &mut it, up, done, retire,
                            [c.index_count, c.instance_count, c.start_index, c.base_vertex as u32, c.start_instance],
                            if isz == 2 { 1 } else { 2 },
                        );
                        let start = c.start_index as u64 * isz;
                        let len = (ib.size as u64).saturating_sub(start);
                        let enc = it.enc.as_ref().unwrap();
                        let t = crate::stats::ops_enabled().then(std::time::Instant::now);
                        crate::calls::n(crate::calls::K::DrawIndexed, 1);
                        unsafe {
                            enc.drawIndexedPrimitives_indexCount_indexType_indexBuffer_indexBufferLength_instanceCount_baseVertex_baseInstance(
                                it.prim(), c.index_count as _, ty, ib.gpu_va + start, len as _, c.instance_count as _, c.base_vertex as _, c.start_instance as _,
                            )
                        };
                        crate::stats::lap(t, crate::stats::OP_DRAW_CALL);
                    }
                }
                wire::M4DX_OP_COPY_TEXTURE_TO_BUFFER => {
                    let c = read::<wire::m4dx_cmd_copy_buffer_to_texture>(rec)?;
                    it.end_render();
                    let (Some(t), Some(b)) = (unsafe { handles::texture(c.dst) }, unsafe { handles::buffer(c.src) }) else { return Err("bad copy texture->buffer") };
                    if !sub_ok(&t, c.mip, c.slice) {
                        bytes = &bytes[size..];
                        continue;
                    }
                    flush_deferred_overlap(cb, &mut it, b.gpu_va, b.mtl.length() as u64)?;
                    // The texture (c.dst here) is the source, the buffer (c.src) the destination.
                    let ext = c.row_pitch as u64 * c.rows_per_image.max(c.hgt).max(1) as u64 * c.d.max(1) as u64;
                    let acc = CopyAccess { src: CopyAccess::sub(c.dst, c.mip, c.slice, c.plane), dst: CopyAccess::range(c.src, c.src_offset, ext) };
                    let enc = self.copy_encoder(cb, &mut it, acc)?;
                    unsafe {
                        enc.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage_options(
                            &t.mtl,
                            c.slice as _,
                            c.mip as _,
                            MTLOrigin { x: c.x as _, y: c.y as _, z: c.z as _ },
                            MTLSize { width: c.w as _, height: c.hgt.max(1) as _, depth: c.d.max(1) as _ },
                            &b.mtl,
                            c.src_offset as _,
                            c.row_pitch as _,
                            (c.row_pitch as u64 * c.rows_per_image.max(1) as u64) as _,
                            plane_option(&t, c.plane),
                        )
                    };
                    // D24 depth is stored as float32 (Apple GPUs have no 24-bit depth): convert the
                    // copied texels to D3D's UNORM24-in-32-bits.
                    if c.plane == 0 && matches!(t.dxgi_format, 44 | 45) {
                        let k = self.device.clear.get_or_init(|| crate::clear::Kernels::new(&self.device));
                        if let Ok(k) = k {
                            let p = k.pipeline(&self.device, "d24_from_f32").ok_or("d24 kernel")?;
                            let mut args = Vec::with_capacity(16);
                            args.extend_from_slice(&(b.gpu_va + c.src_offset).to_le_bytes());
                            args.extend_from_slice(&(c.row_pitch / 4).to_le_bytes());
                            args.extend_from_slice(&(c.row_pitch * c.rows_per_image.max(1) / 4).to_le_bytes());
                            let (cpu, gpu) = up.alloc(&self.device, args.len() as u64, done, retire).ok_or("upload ring")?;
                            unsafe { std::ptr::copy_nonoverlapping(args.as_ptr(), cpu, args.len()) };
                            let enc = self.transfer_encoder(cb, &mut it)?;
                            enc.setComputePipelineState(&p);
                            self.tset(gpu, 0);
                            enc.setArgumentTable(Some(&self.table));
                            enc.dispatchThreads_threadsPerThreadgroup(
                                MTLSize { width: c.w as _, height: c.hgt.max(1) as _, depth: c.d.max(1) as _ },
                                MTLSize { width: 8, height: 8, depth: 1 },
                            );
                        }
                    }
                }
                wire::M4DX_OP_COPY_TEXTURE => {
                    let c = read::<wire::m4dx_cmd_copy_texture>(rec)?;
                    // M4DX_ENC_FOLD: the plain copy continues the open compute encoder (copy_encoder).
                    let fold = enc_fold();
                    if fold {
                        it.end_render();
                    } else {
                        it.end_encoder();
                    }
                    let (Some(s), Some(d)) = (unsafe { handles::texture(c.src) }, unsafe { handles::texture(c.dst) }) else { return Err("bad copy texture") };
                    if !sub_ok(&s, c.src_mip, c.src_slice) || !sub_ok(&d, c.dst_mip, c.dst_slice) {
                        bytes = &bytes[size..];
                        continue;
                    }
                    let (w, h, dd) = if c.w == 0 {
                        ((s.width >> c.src_mip).max(1), (s.height >> c.src_mip).max(1), (s.depth >> c.src_mip).max(1))
                    } else {
                        (c.w, c.hgt.max(1), c.d.max(1))
                    };
                    let (sp, dp) = (c.planes & 0xff, (c.planes >> 8) & 0xff);
                    let depth_involved = crate::formats::is_depth(s.mtl.pixelFormat()) || crate::formats::is_depth(d.mtl.pixelFormat());
                    // A texture-to-texture copy of a depth-stencil format moves both planes; a
                    // one-plane copy (CopyTextureRegion) has to stage through a buffer too.
                    let one_plane = c.planes & wire::M4DX_COPY_ONE_PLANE != 0 && s.mtl.pixelFormat() == MTLPixelFormat::Depth32Float_Stencil8;
                    if depth_involved && (s.mtl.pixelFormat() != d.mtl.pixelFormat() || sp != dp || one_plane) {
                        // Depth/stencil plane <-> colour texture: Metal only copies between identical
                        // formats, so stage through a buffer with plane-selecting blit options.
                        let Some(bpp) = plane_bpp(&s, sp) else {
                            bytes = &bytes[size..];
                            continue;
                        };
                        let pitch = w as usize * bpp;
                        let image = pitch * h as usize;
                        let (buf, off) = up.scratch(&self.device, (image * dd as usize) as u64, done, retire).ok_or("scratch")?;
                        it.end_compute();
                        let enc = new_cenc(cb, "copy_stage").ok_or("no compute encoder")?;
                        it.sync.transfer(ProtocolObject::from_ref(&*enc));
                        unsafe {
                            enc.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage_options(
                                &s.mtl, c.src_slice as _, c.src_mip as _, MTLOrigin { x: c.sx as _, y: c.sy as _, z: c.sz as _ },
                                MTLSize { width: w as _, height: h as _, depth: dd as _ }, &buf, off as _, pitch, image, plane_option(&s, sp),
                            );
                        }
                        enc.endEncoding();
                        let enc = new_cenc(cb, "copy_stage2").ok_or("no compute encoder")?;
                        full_barrier(ProtocolObject::from_ref(&*enc));
                        unsafe {
                            enc.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin_options(
                                &buf, off as _, pitch, image, MTLSize { width: w as _, height: h as _, depth: dd as _ }, &d.mtl, c.dst_slice as _,
                                c.dst_mip as _, MTLOrigin { x: c.dx as _, y: c.dy as _, z: c.dz as _ }, plane_option(&d, dp),
                            );
                        }
                        enc.endEncoding();
                        bytes = &bytes[size..];
                        continue;
                    }
                    // Block-compressed <-> uncompressed with the same element size (D3D12 copies a
                    // BC block to/from one texel, e.g. BC3 <-> R32G32B32A32_UINT): Metal only copies
                    // texture to texture between matching formats, so stage through a buffer.
                    let (sf, df) = (s.mtl.pixelFormat(), d.mtl.pixelFormat());
                    let (sb, db) = (crate::formats::block_info(sf), crate::formats::block_info(df));
                    if sb.is_some() != db.is_some() {
                        let (bpe, (sw, sh), (dw, dh)) = match (sb, db) {
                            // Source blocks -> destination texels.
                            (Some((bw, bytes)), None) => (bytes, (w, h), (w.div_ceil(bw), h.div_ceil(bw))),
                            // Source texels -> destination blocks, clipped to the destination mip.
                            (None, Some((bw, bytes))) => {
                                let mw = (d.width >> c.dst_mip).max(1).saturating_sub(c.dx);
                                let mh = (d.height >> c.dst_mip).max(1).saturating_sub(c.dy);
                                (bytes, (w, h), ((w * bw).min(mw), (h * bw).min(mh)))
                            }
                            _ => unreachable!(),
                        };
                        let other = if sb.is_some() { df } else { sf };
                        if crate::formats::bytes_per_element(other) != Some(bpe) {
                            bytes = &bytes[size..];
                            continue;
                        }
                        // Rows of elements: blocks on the compressed side, texels on the other.
                        let (ew, eh) = if sb.is_some() { (dw, dh) } else { (sw, sh) };
                        let pitch = ew as usize * bpe as usize;
                        let image = pitch * eh as usize;
                        let (buf, off) = up.scratch(&self.device, (image * dd as usize) as u64, done, retire).ok_or("scratch")?;
                        it.end_compute();
                        let enc = new_cenc(cb, "copy_bc").ok_or("no compute encoder")?;
                        it.sync.transfer(ProtocolObject::from_ref(&*enc));
                        unsafe {
                            enc.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                                &s.mtl, c.src_slice as _, c.src_mip as _, MTLOrigin { x: c.sx as _, y: c.sy as _, z: c.sz as _ },
                                MTLSize { width: sw as _, height: sh as _, depth: dd as _ }, &buf, off as _, pitch, image,
                            );
                        }
                        enc.endEncoding();
                        let enc = new_cenc(cb, "copy_bc2").ok_or("no compute encoder")?;
                        full_barrier(ProtocolObject::from_ref(&*enc));
                        unsafe {
                            enc.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                                &buf, off as _, pitch, image, MTLSize { width: dw as _, height: dh as _, depth: dd as _ }, &d.mtl, c.dst_slice as _,
                                c.dst_mip as _, MTLOrigin { x: c.dx as _, y: c.dy as _, z: c.dz as _ },
                            );
                        }
                        enc.endEncoding();
                        bytes = &bytes[size..];
                        continue;
                    }
                    // M4DX_TEX_USAGE_NARROW: a texture-to-texture copy between two formats where either
                    // side lacks PixelFormatView (so may be compressed) stages through a buffer: Metal's
                    // copy between formats of different layouts reads compressed data wrong (vkd3d
                    // test_copy_texture_mismatch_format). Same texel size: the raw bytes, as before. A
                    // size mismatch (invalid D3D12) is dropped, which leaves the destination unchanged.
                    let pfv = |t: &crate::device::Texture| t.mtl.usage().contains(MTLTextureUsage::PixelFormatView);
                    if sf != df && !(pfv(&s) && pfv(&d)) {
                        let (Some(sbpe), Some(dbpe)) = (crate::formats::bytes_per_element(sf), crate::formats::bytes_per_element(df)) else {
                            bytes = &bytes[size..];
                            continue;
                        };
                        if sbpe != dbpe {
                            static ONCE: std::sync::Once = std::sync::Once::new();
                            ONCE.call_once(|| eprintln!("m4dx: copy between {sf:?} and {df:?} (texel sizes differ, not valid D3D12) skipped"));
                            bytes = &bytes[size..];
                            continue;
                        }
                        let pitch = w as usize * sbpe as usize;
                        let image = pitch * h as usize;
                        let (buf, off) = up.scratch(&self.device, (image * dd as usize) as u64, done, retire).ok_or("scratch")?;
                        it.end_compute();
                        let enc = new_cenc(cb, "copy_fmt").ok_or("no compute encoder")?;
                        it.sync.transfer(ProtocolObject::from_ref(&*enc));
                        unsafe {
                            enc.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                                &s.mtl, c.src_slice as _, c.src_mip as _, MTLOrigin { x: c.sx as _, y: c.sy as _, z: c.sz as _ },
                                MTLSize { width: w as _, height: h as _, depth: dd as _ }, &buf, off as _, pitch, image,
                            );
                        }
                        enc.endEncoding();
                        let enc = new_cenc(cb, "copy_fmt2").ok_or("no compute encoder")?;
                        full_barrier(ProtocolObject::from_ref(&*enc));
                        unsafe {
                            enc.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                                &buf, off as _, pitch, image, MTLSize { width: w as _, height: h as _, depth: dd as _ }, &d.mtl, c.dst_slice as _,
                                c.dst_mip as _, MTLOrigin { x: c.dx as _, y: c.dy as _, z: c.dz as _ },
                            );
                        }
                        enc.endEncoding();
                        bytes = &bytes[size..];
                        continue;
                    }
                    // Depth-stencil copies move both planes: whole textures for M4DX_BARRIER_RELAX=c.
                    let acc = if depth_involved {
                        CopyAccess::handles(c.src, c.dst)
                    } else {
                        CopyAccess { src: CopyAccess::sub(c.src, c.src_mip, c.src_slice, 0), dst: CopyAccess::sub(c.dst, c.dst_mip, c.dst_slice, 0) }
                    };
                    let enc = if fold {
                        if it.folds_into() {
                            fold_noted("copy_tex");
                        }
                        self.copy_encoder(cb, &mut it, acc)?
                    } else {
                        let enc = new_cenc(cb, "copy_tex").ok_or("no compute encoder")?;
                        if it.sync.copy_known(c.src, c.dst) {
                            crate::passlog::ev(|| "C t copy_texture n".to_string());
                            it.sync.copy(ProtocolObject::from_ref(&*enc), false, &acc);
                        } else {
                            it.sync.transfer(ProtocolObject::from_ref(&*enc));
                        }
                        enc
                    };
                    unsafe {
                        enc.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                            &s.mtl,
                            c.src_slice as _,
                            c.src_mip as _,
                            MTLOrigin { x: c.sx as _, y: c.sy as _, z: c.sz as _ },
                            MTLSize { width: w as _, height: h as _, depth: dd as _ },
                            &d.mtl,
                            c.dst_slice as _,
                            c.dst_mip as _,
                            MTLOrigin { x: c.dx as _, y: c.dy as _, z: c.dz as _ },
                        )
                    };
                    if !fold {
                        enc.endEncoding();
                    }
                }
                wire::M4DX_OP_WRITE_QUERY => {
                    let c = read::<wire::m4dx_cmd_write_query>(rec)?;
                    let Some(dst) = (unsafe { handles::buffer(c.buffer) }) else { return Err("bad query heap") };
                    if c.kind == wire::M4DX_QUERY_TIMESTAMP {
                        let at = if it.cenc.is_some() {
                            crate::stats::TS_AT_COMPUTE
                        } else if it.enc.is_some() {
                            crate::stats::TS_AT_RENDER
                        } else if it.carry.is_some() || ts_carried {
                            crate::stats::TS_AT_CARRY
                        } else {
                            crate::stats::TS_AT_NONE
                        };
                        crate::stats::count(at, 1);
                        if crate::timestamps::inline() && self.stamp_inline(cb, &mut it, &dst, c.offset)? {
                            bytes = &bytes[size..];
                            continue;
                        }
                    }
                    let occl = matches!(c.kind, wire::M4DX_QUERY_OCCLUSION_BEGIN | wire::M4DX_QUERY_OCCLUSION_END | wire::M4DX_QUERY_BINARY_END);
                    if occl {
                        crate::passlog::ev(|| format!("q {} {} {}", match c.kind { wire::M4DX_QUERY_OCCLUSION_BEGIN => "b", wire::M4DX_QUERY_BINARY_END => "B", _ => "e" }, (c.offset / c.size.max(1) as u64), it.enc.is_some() as u8));
                        it.occlusion_seen = true;
                        if !no_query_in_pass() && self.occlusion_in_pass(cb, &mut it, up, done, retire, &c, dst.gpu_va + c.offset) {
                            bytes = &bytes[size..];
                            continue;
                        }
                    }
                    it.end_encoder();
                    if c.kind == wire::M4DX_QUERY_PSTATS_BEGIN || c.kind == wire::M4DX_QUERY_PSTATS_END {
                        self.pstats_query(cb, &mut it, up, done, retire, &c, &dst)?;
                        bytes = &bytes[size..];
                        continue;
                    }
                    if c.kind == wire::M4DX_QUERY_SO_BEGIN || c.kind == wire::M4DX_QUERY_SO_END {
                        // BeginQuery snapshots the list's SO counters into the slot; EndQuery stores
                        // counters minus that snapshot.
                        if it.so_stats_gpu == 0 {
                            let (cpu, gpu) = up.alloc(&self.device, 16, done, retire).ok_or("upload ring")?;
                            unsafe { std::ptr::write_bytes(cpu, 0, 16) };
                            it.so_stats_gpu = gpu;
                            let (chunk, off) = up.last();
                            it.so_stats = Some((chunk, off as u64));
                        }
                        let k = self.device.so_kernels.get_or_init(|| crate::so::Kernels::new(&self.device));
                        let Ok(k) = k else { return Err("SO kernels") };
                        let slot = dst.gpu_va + c.offset;
                        let enc = new_cenc(cb, "query_so").ok_or("no compute encoder")?;
                        it.sync.internal(ProtocolObject::from_ref(&*enc));
                        if c.kind == wire::M4DX_QUERY_SO_BEGIN {
                            let Some((b, off)) = &it.so_stats else { return Err("SO stats buffer") };
                            unsafe { enc.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(b, *off as _, &dst.mtl, c.offset as _, 16) };
                        } else {
                            let mut args = Vec::with_capacity(16);
                            args.extend_from_slice(&it.so_stats_gpu.to_le_bytes());
                            args.extend_from_slice(&slot.to_le_bytes());
                            let (cpu, gpu) = up.alloc(&self.device, 16, done, retire).ok_or("upload ring")?;
                            unsafe { std::ptr::copy_nonoverlapping(args.as_ptr(), cpu, 16) };
                            enc.setComputePipelineState(k.query_end());
                            self.tset(gpu, 0);
                            enc.setArgumentTable(Some(&self.table));
                            enc.dispatchThreadgroups_threadsPerThreadgroup(MTLSize { width: 1, height: 1, depth: 1 }, MTLSize { width: 1, height: 1, depth: 1 });
                        }
                        enc.endEncoding();
                        bytes = &bytes[size..];
                        continue;
                    }
                    if matches!(c.kind, wire::M4DX_QUERY_OCCLUSION_BEGIN | wire::M4DX_QUERY_OCCLUSION_END | wire::M4DX_QUERY_BINARY_END) {
                        self.close_occlusion_segment(cb, &mut it, up, done, retire)?;
                    }
                    match c.kind {
                        wire::M4DX_QUERY_OCCLUSION_END | wire::M4DX_QUERY_BINARY_END => {
                            let slot = dst.gpu_va + c.offset;
                            it.occlusion.retain(|&q| q != slot);
                            self.open_occlusion_segment(&mut it, up, done, retire)?;
                            if c.kind == wire::M4DX_QUERY_BINARY_END {
                                let k = self.device.clear.get_or_init(|| crate::clear::Kernels::new(&self.device));
                                if let Ok(k) = k {
                                    let p = k.pipeline(&self.device, "query_bool").ok_or("query kernel")?;
                                    let args = (dst.gpu_va + c.offset).to_le_bytes();
                                    let (cpu, gpu) = up.alloc(&self.device, 8, done, retire).ok_or("upload ring")?;
                                    unsafe { std::ptr::copy_nonoverlapping(args.as_ptr(), cpu, 8) };
                                    let enc = new_cenc(cb, "query_bool").ok_or("no compute encoder")?;
                                    it.sync.internal(ProtocolObject::from_ref(&*enc));
                                    enc.setComputePipelineState(&p);
                                    self.tset(gpu, 0);
                                    enc.setArgumentTable(Some(&self.table));
                                    enc.dispatchThreads_threadsPerThreadgroup(MTLSize { width: 1, height: 1, depth: 1 }, MTLSize { width: 1, height: 1, depth: 1 });
                                    enc.endEncoding();
                                }
                            }
                            bytes = &bytes[size..];
                            continue;
                        }
                        wire::M4DX_QUERY_OCCLUSION_BEGIN => {
                            // The slot is zeroed below (BeginQuery restarts the count).
                            let slot = dst.gpu_va + c.offset;
                            if !it.occlusion.contains(&slot) {
                                it.occlusion.push(slot);
                            }
                            self.open_occlusion_segment(&mut it, up, done, retire)?;
                        }
                        wire::M4DX_QUERY_TIMESTAMP => {
                            let ts = self.device.timestamps.get_or_init(|| crate::timestamps::Timestamps::new(&self.device));
                            match ts {
                                Ok(ts) => {
                                    it.end_encoder();
                                    crate::passlog::ev(|| "J b".to_string());
                                    if ts.write(cb, &dst, c.offset)? {
                                        it.sync.need_int(MTLStages::Blit, MTLStages::All);
                                    }
                                    bytes = &bytes[size..];
                                    continue;
                                }
                                Err(e) => {
                                    static ONCE: std::sync::Once = std::sync::Once::new();
                                    ONCE.call_once(|| eprintln!("m4dx: GPU timestamps unavailable ({e}); query timestamps are CPU encode time"));
                                }
                            }
                        }
                        _ => {}
                    }
                    let size = c.size.clamp(8, 256) as usize;
                    let (cpu, _) = up.alloc(&self.device, size as u64, done, retire).ok_or("upload ring")?;
                    let (chunk, off) = up.last();
                    let mut v = vec![0u8; size];
                    match c.kind {
                        wire::M4DX_QUERY_TIMESTAMP => v[..8].copy_from_slice(&timestamp_ns().to_le_bytes()),
                        wire::M4DX_QUERY_OCCLUSION => v[..8].copy_from_slice(&1u64.to_le_bytes()),
                        _ => {}
                    }
                    unsafe { std::ptr::copy_nonoverlapping(v.as_ptr(), cpu, size) };
                    let enc = new_cenc(cb, "query_write").ok_or("no compute encoder")?;
                    it.sync.internal(ProtocolObject::from_ref(&*enc));
                    unsafe { enc.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(&chunk, off as _, &dst.mtl, c.offset as _, size) };
                    enc.endEncoding();
                }
                wire::M4DX_OP_EXECUTE_INDIRECT => {
                    let c = read::<wire::m4dx_cmd_execute_indirect>(rec)?;
                    // Each command is GPU work of its own: count them towards the split.
                    records = records.saturating_add(c.max_count / 16);
                    let Some(args) = (unsafe { handles::buffer(c.args) }) else { return Err("bad indirect args") };
                    let which = (c.kind == wire::M4DX_INDIRECT_DISPATCH) as usize;
                    // Words per record, and the word that makes a record a no-op (instance or group count).
                    let (rec_w, zero) = match c.kind {
                        wire::M4DX_INDIRECT_DRAW => (4u32, 1u32),
                        wire::M4DX_INDIRECT_DRAW_INDEXED => (5, 1),
                        _ => (3, 0),
                    };
                    // Root-argument patches as (source word in the record, destination word in the
                    // top-level argument buffer, words); dropped when no root signature is bound.
                    let mut patches: Vec<(u32, u32, u32)> = Vec::new();
                    let root_words = (it.root[which].data.len() / 4) as u32;
                    if let Some(sig) = &it.root[which].sig {
                        for p in &c.patch[..(c.npatch as usize).min(c.patch.len())] {
                            let Some(&off) = sig.offsets.get(p.root_index as usize) else { continue };
                            let dst = off / 4 + p.dest_word;
                            if dst + p.words <= root_words {
                                patches.push((p.src_offset / 4, dst, p.words));
                            }
                        }
                    }
                    // (gpu address of the first draw/dispatch record, record stride, per-command root
                    // arguments (gpu address, stride)): the app's buffer when nothing needs rewriting,
                    // otherwise scratch filled by the indirect_multi kernel.
                    let (mut base, mut stride) = (args.gpu_va + c.args_offset + c.draw_offset as u64, c.stride as u64);
                    let mut src: (Retained<ProtocolObject<dyn MTLBuffer>>, u64) = (args.mtl.0.clone(), c.args_offset + c.draw_offset as u64);
                    let mut tlabs: Option<(u64, u64)> = None;
                    let mut tlab_src: Option<(Retained<ProtocolObject<dyn MTLBuffer>>, u64)> = None;
                    let counted = c.count_buffer != 0;
                    if c.max_count > 0 && (counted || !patches.is_empty()) {
                        let count_va = if counted {
                            let Some(cnt) = (unsafe { handles::buffer(c.count_buffer) }) else { return Err("bad indirect count") };
                            cnt.gpu_va + c.count_offset
                        } else {
                            0
                        };
                        let here = bytes.len();
                        while ei_slots.front().is_some_and(|p| p.key > here || p.retire != retire) {
                            ei_slots.pop_front();
                        }
                        let slot = if ei_slots.front().is_some_and(|p| p.key == here) { ei_slots.pop_front() } else { None };
                        let max = c.max_count as u64;
                        if slot.is_none() {
                            it.end_encoder();
                        }
                        let (abuf, aoff) = match &slot {
                            Some(p) => p.dst_buf.clone(),
                            None => up.scratch(&self.device, max * rec_w as u64 * 4, done, retire).ok_or("scratch")?,
                        };
                        let dst = slot.as_ref().map_or(abuf.gpuAddress() + aoff, |p| p.dst);
                        let (mut root_va, mut tlab_va) = (0u64, 0u64);
                        // Words per root-argument copy, 16-byte aligned (the upload allocation is
                        // 256-byte rounded, so the kernel may read the padding words).
                        let rw = if patches.is_empty() { 0 } else { root_words.next_multiple_of(4) };
                        if !patches.is_empty() {
                            let data = &it.root[which].data;
                            let (cpu, gpu) = up.alloc(&self.device, data.len() as u64, done, retire).ok_or("upload ring")?;
                            unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), cpu, data.len()) };
                            root_va = gpu;
                            let (tbuf, toff) = up.scratch(&self.device, max * rw as u64 * 4, done, retire).ok_or("scratch")?;
                            tlab_va = tbuf.gpuAddress() + toff;
                            tlabs = Some((tlab_va, rw as u64 * 4));
                            tlab_src = Some((tbuf, toff));
                        }
                        let a = ei_block(
                            [args.gpu_va + c.args_offset, dst, count_va, root_va, tlab_va],
                            c.stride / 4, rec_w, c.max_count, zero, c.draw_offset / 4, counted, rw, &patches,
                        );
                        if let Some(p) = slot {
                            // Its dispatch is encoded already and reads this when the command buffer runs.
                            unsafe { std::ptr::copy_nonoverlapping(a.as_ptr(), p.block, a.len()) };
                        } else {
                            let k = self.device.clear.get_or_init(|| crate::clear::Kernels::new(&self.device));
                            let Ok(k) = k else { return Err("indirect kernels") };
                            let p = k.pipeline(&self.device, "indirect_multi").ok_or("indirect kernel")?;
                            let (cpu, gpu) = up.alloc(&self.device, a.len() as u64, done, retire).ok_or("upload ring")?;
                            unsafe { std::ptr::copy_nonoverlapping(a.as_ptr(), cpu, a.len()) };
                            let enc = new_cenc(cb, "ei_args").ok_or("no compute encoder")?;
                            it.sync.internal(ProtocolObject::from_ref(&*enc));
                            enc.setComputePipelineState(&p);
                            let run = |block: u64, n: u32| {
                                self.tset(block, 0);
                                enc.setArgumentTable(Some(&self.table));
                                enc.dispatchThreads_threadsPerThreadgroup(MTLSize { width: n as _, height: 1, depth: 1 }, MTLSize { width: 64, height: 1, depth: 1 });
                            };
                            run(gpu, c.max_count);
                            // The draws that follow, up to a command their records could depend on.
                            if ei_hoist() && c.kind != wire::M4DX_INDIRECT_DISPATCH && it.pipeline.as_ref().is_none_or(|p| p.emu.is_none()) {
                                ei_slots.clear();
                                let mut rest = &bytes[size..];
                                #[cfg(test)]
                                let mut pos = it.pos;
                                while rest.len() >= size_of::<wire::m4dx_cmd_header>() && ei_slots.len() < 8192 {
                                    let h = read_partial::<wire::m4dx_cmd_header>(rest);
                                    let n = h.size as usize;
                                    if n < size_of::<wire::m4dx_cmd_header>() || n > rest.len() {
                                        break;
                                    }
                                    #[cfg(test)]
                                    {
                                        pos += 1;
                                        sync_fuzz::at(pos); // the dispatch below belongs to that command
                                    }
                                    if h.op as u32 != wire::M4DX_OP_EXECUTE_INDIRECT {
                                        if !ei_hoist_past(rest) {
                                            break;
                                        }
                                        rest = &rest[n..];
                                        continue;
                                    }
                                    let c = read::<wire::m4dx_cmd_execute_indirect>(&rest[..n])?;
                                    let (rec_w, zero) = match c.kind {
                                        wire::M4DX_INDIRECT_DRAW => (4u32, 1u32),
                                        wire::M4DX_INDIRECT_DRAW_INDEXED => (5, 1),
                                        _ => break,
                                    };
                                    if c.max_count > 0 && (c.count_buffer != 0 || c.npatch != 0) {
                                        let Some(args) = (unsafe { handles::buffer(c.args) }) else { break };
                                        let count_va = if c.count_buffer != 0 {
                                            let Some(b) = (unsafe { handles::buffer(c.count_buffer) }) else { break };
                                            b.gpu_va + c.count_offset
                                        } else {
                                            0
                                        };
                                        let (abuf, aoff) = up.scratch(&self.device, c.max_count as u64 * rec_w as u64 * 4, done, retire).ok_or("scratch")?;
                                        let dst = abuf.gpuAddress() + aoff;
                                        let a = ei_block(
                                            [args.gpu_va + c.args_offset, dst, count_va, 0, 0],
                                            c.stride / 4, rec_w, c.max_count, zero, c.draw_offset / 4, c.count_buffer != 0, 0, &[],
                                        );
                                        let (cpu, gpu) = up.alloc(&self.device, a.len() as u64, done, retire).ok_or("upload ring")?;
                                        unsafe { std::ptr::copy_nonoverlapping(a.as_ptr(), cpu, a.len()) };
                                        run(gpu, c.max_count);
                                        ei_slots.push_back(EiSlot { key: rest.len(), retire, block: cpu, dst, dst_buf: (abuf, aoff) });
                                    }
                                    rest = &rest[n..];
                                }
                                #[cfg(test)]
                                sync_fuzz::at(it.pos);
                            }
                            enc.endEncoding();
                        }
                        (base, stride) = (dst, rec_w as u64 * 4);
                        src = (abuf.clone(), aoff);
                    }
                    // Emulated (mesh) pipelines draw the records from the CPU (emu_indirect), and emu_draw counts them.
                    let emu = c.kind != wire::M4DX_INDIRECT_DISPATCH && it.pipeline.as_ref().is_some_and(|p| p.emu.is_some());
                    if !it.pstats.is_empty() && c.max_count > 0 && !emu {
                        // Records rewritten by indirect_multi have their count applied already.
                        let count_va = if counted && base == args.gpu_va + c.args_offset + c.draw_offset as u64 {
                            unsafe { handles::buffer(c.count_buffer) }.map_or(0, |b| b.gpu_va + c.count_offset)
                        } else {
                            0
                        };
                        let dispatch = c.kind == wire::M4DX_INDIRECT_DISPATCH;
                        let tg = it.compute.as_ref().filter(|_| dispatch).map_or(0, |p| (p.tg_size.width * p.tg_size.height * p.tg_size.depth) as u32);
                        let (mode, flags) = if dispatch { (2u32, 0u32) } else { (0, it.pstats_flags()) };
                        self.pstats_indirect(cb, &mut it, up, done, retire, base, count_va, (stride / 4) as u32, c.max_count, mode, flags, tg)?;
                    }
                    if c.kind == wire::M4DX_INDIRECT_DISPATCH {
                        it.end_render();
                        // M4DX_PSO_DEFER: `get` waits for the compile; a failed one drops the dispatches.
                        if let Some(p) = it.compute.clone().filter(|p| !p.skip && c.max_count > 0 && p.state.get().is_some()) {
                            // All the commands in one compute encoder, like consecutive Dispatch calls
                            // (D3D12 doesn't order them either). One encoder per command made
                            // vkd3d's test_execute_indirect_state_predication (~800k dispatches in
                            // a list) overrun the GPU watchdog.
                            let enc = match &it.cenc {
                                Some(e) => {
                                    let e = e.clone();
                                    it.sync.app_continue(ProtocolObject::from_ref(&*e), None);
                                    it.pl_cops += 1;
                                    crate::timestamps::work(); // no shared stamp across this (M4DX_TS_MERGE)
                                    e
                                }
                                None => {
                                    let e = new_cenc(cb, "ei_dispatch").ok_or("no compute encoder")?;
                                    it.sync.app(ProtocolObject::from_ref(&*e), None);
                                    it.cenc = Some(e.clone());
                                    it.ctab_bound = false;
                                    it.cpso = None;
                                    e
                                }
                            };
                            enc.setComputePipelineState(p.state.get().unwrap());
                            it.cpso = None;
                            crate::faultlog::dispatch(cb, p.hash, 0);
                            self.bind_root(&mut it, 1, up, done, retire)?;
                            crate::calls::n(crate::calls::K::DispatchIndirect, c.max_count as u64);
                            for i in 0..c.max_count as u64 {
                                if let Some((t, ts)) = tlabs {
                                    self.tset(t + i * ts, 2);
                                }
                                self.bind_compute_table(&mut it, &enc);
                                unsafe { enc.dispatchThreadgroupsWithIndirectBuffer_threadsPerThreadgroup(base + i * stride, p.tg_size) };
                            }
                        }
                    } else if it.pipeline.as_ref().is_some_and(|p| p.emu.is_some()) {
                        // Mesh pipelines have no indirect vertex draws: read the records back and
                        // draw them directly (slow path; GS/tessellation/SO with ExecuteIndirect).
                        static ONCE: std::sync::Once = std::sync::Once::new();
                        ONCE.call_once(|| eprintln!("m4dx: ExecuteIndirect with a GS/tessellation pipeline waits for the GPU (slow path)"));
                        it.end_encoder();
                        let n = c.max_count.min(4096);
                        let bytes_n = (n as u64 * stride).max(4);
                        let roots_n = tlabs.map_or(0, |(_, ts)| n as u64 * ts);
                        let fits = bytes_n <= UPLOAD_CHUNK && roots_n <= UPLOAD_CHUNK;
                        if !fits || c.max_count > n {
                            let hashes = it.pipeline.as_ref().map_or([0; 2], |p| p.shader_hashes);
                            if first_drop(hashes) {
                                let read = if fits { n } else { 0 };
                                eprintln!(
                                    "m4dx: ExecuteIndirect with GS/tessellation pipeline {:016x}/{:016x}: {read} of at most {} commands are drawn, any others are dropped",
                                    hashes[0], hashes[1], c.max_count
                                );
                            }
                        }
                        if n > 0 && fits {
                            let (cpu, gpu) = up.alloc(&self.device, bytes_n, done, retire).ok_or("upload ring")?;
                            let (chunk, off) = up.last();
                            let enc = new_cenc(cb, "ei_emu").ok_or("no compute encoder")?;
                            it.sync.internal(ProtocolObject::from_ref(&*enc));
                            unsafe { enc.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(&src.0, src.1 as _, &chunk, off as _, bytes_n as _) };
                            // Reading them back from `it.root` would find them zeroed (below).
                            if let (Some((_, ts)), Some((tbuf, toff))) = (tlabs, &tlab_src) {
                                let (rcpu, rgpu) = up.alloc(&self.device, roots_n, done, retire).ok_or("upload ring")?;
                                let (chunk, off) = up.last();
                                unsafe { enc.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(tbuf, *toff as _, &chunk, off as _, roots_n as _) };
                                emu_roots = Some((rcpu as *const u8, rgpu, ts, patches.clone()));
                            }
                            enc.endEncoding();
                            emu_indirect = Some((cpu as *const u32, gpu, n, stride, c.kind));
                        }
                    } else if {
                        it.rr_any_args = tlabs.is_some();
                        let ok = self.prepare_draw(cb, &mut it, up, done, retire);
                        it.rr_any_args = false;
                        ok
                    } {
                        crate::calls::n(crate::calls::K::DrawIndirect, c.max_count as u64);
                        let mut ib = it.ib;
                        if c.kind == wire::M4DX_INDIRECT_DRAW_INDEXED && ib.gpu_va == 0 {
                            // No index buffer: every index reads as 0 (see DRAW_INDEXED). One zero is enough: Metal takes 0
                            // for indices past the length it is given.
                            let zeros = self.device.null_vertices().ok_or("null index buffer")?;
                            ib = wire::m4dx_cmd_set_index_buffer { gpu_va: zeros, size: 4, format: 42, ..ib };
                        }
                        // The vertex shader reads its draw arguments (bind_draw_params) from the record itself, as the
                        // runtime header's IRRuntimeDraw(Indexed)Primitives with an indirect buffer do.
                        let params = it.pipeline.as_ref().is_some_and(|p| p.needs_draw_params);
                        if params {
                            let index_type = match c.kind {
                                wire::M4DX_INDIRECT_DRAW_INDEXED => 1 + index_is_32(ib.format) as u32,
                                _ => 0,
                            };
                            let (cpu, gpu) = up.alloc(&self.device, 4, done, retire).ok_or("upload ring")?;
                            unsafe { std::ptr::write_unaligned(cpu as *mut u32, index_type) };
                            self.tset(gpu, 5);
                        }
                        for i in 0..c.max_count as u64 {
                            if let Some((t, ts)) = tlabs {
                                self.tset(t + i * ts, 2);
                            }
                            let at = base + i * stride;
                            if params {
                                self.tset(at, 4);
                            }
                            if params || tlabs.is_some() {
                                self.bind_render_table(&mut it, MTLRenderStages::Vertex | MTLRenderStages::Fragment);
                            }
                            let enc = it.enc.as_ref().unwrap();
                            if c.kind == wire::M4DX_INDIRECT_DRAW_INDEXED {
                                #[cfg(test)]
                                tests::INDEX_BUFFERS.with(|v| v.borrow_mut().push((ib.gpu_va, ib.size)));
                                let ty = if !index_is_32(ib.format) { MTLIndexType::UInt16 } else { MTLIndexType::UInt32 };
                                unsafe { enc.drawIndexedPrimitives_indexType_indexBuffer_indexBufferLength_indirectBuffer(it.prim(), ty, ib.gpu_va, ib.size as _, at) };
                            } else {
                                enc.drawPrimitives_indirectBuffer(it.prim(), at);
                            }
                        }
                    }
                    // Root arguments an ExecuteIndirect changed are undefined afterwards; zero them,
                    // as native drivers leave them (vkd3d-proton execute_indirect_multi_dispatch_*).
                    if !patches.is_empty() {
                        zero_root(&mut it.root[which].data, &patches);
                    }
                }
                wire::M4DX_OP_WRITE_IMMEDIATE => {
                    let c = read::<wire::m4dx_cmd_write_immediate>(rec)?;
                    flush_deferred_overlap(cb, &mut it, c.gpu_va, 4)?;
                    it.end_encoder();
                    let k = self.device.clear.get_or_init(|| crate::clear::Kernels::new(&self.device));
                    let Ok(k) = k else { return Err("write kernel") };
                    let p = k.pipeline(&self.device, "write_u32").ok_or("write kernel")?;
                    let mut a = Vec::with_capacity(16);
                    a.extend_from_slice(&c.gpu_va.to_le_bytes());
                    a.extend_from_slice(&c.value.to_le_bytes());
                    let (cpu, gpu) = up.alloc(&self.device, a.len() as u64, done, retire).ok_or("upload ring")?;
                    unsafe { std::ptr::copy_nonoverlapping(a.as_ptr(), cpu, a.len()) };
                    let enc = new_cenc(cb, "write_imm").ok_or("no compute encoder")?;
                    it.sync.internal(ProtocolObject::from_ref(&*enc));
                    enc.setComputePipelineState(&p);
                    self.tset(gpu, 0);
                    enc.setArgumentTable(Some(&self.table));
                    enc.dispatchThreads_threadsPerThreadgroup(MTLSize { width: 1, height: 1, depth: 1 }, MTLSize { width: 1, height: 1, depth: 1 });
                    enc.endEncoding();
                }
                wire::M4DX_OP_CLEAR_UAV => {
                    let mut c = read::<wire::m4dx_cmd_clear_uav>(rec)?;
                    // M4DX_ENC_FOLD: the clear kernel continues the open compute encoder (transfer_encoder).
                    let fold = enc_fold();
                    if fold {
                        it.end_render();
                    } else {
                        it.end_encoder();
                    }
                    let tex = if c.texture != 0 { unsafe { handles::texture(c.texture) } } else { None };
                    // M4DX_RT_COMPRESS: a UAV clear is a UAV use; a compressed texture's UAV contents are
                    // in its twin (the descriptor's view_id already names a view of it).
                    let twin = tex.as_deref().and_then(|t| t.rtc.as_deref()).and_then(|r| {
                        r.note_uav();
                        r.twin(&self.device)
                    });
                    // A uint clear of a float texture whose bits must stay exact: write the packed texel
                    // through an integer alias view of the cleared mip and slices.
                    let mut skip = false;
                    if let (Some(t), 2 | 4 | 8) = (tex.as_deref(), c.elem_bytes) {
                        let tm: &ProtocolObject<dyn MTLTexture> = twin.unwrap_or(&t.mtl);
                        let fmt = match c.elem_bytes {
                            2 => MTLPixelFormat::R16Uint,
                            4 => MTLPixelFormat::R32Uint,
                            _ => MTLPixelFormat::RG32Uint,
                        };
                        let layers = tm.arrayLength() as u32 * if matches!(t.ty, MTLTextureType::TypeCube | MTLTextureType::TypeCubeArray) { 6 } else { 1 };
                        let first = c.first_slice.min(layers.max(1) - 1);
                        let n = if c.slices == 0 { layers.max(1) - first } else { c.slices.min(layers.max(1) - first) };
                        let ty = crate::device::view_mtl_type(c.view_type).unwrap_or(t.ty);
                        let ty = if matches!(ty, MTLTextureType::TypeCube | MTLTextureType::TypeCubeArray) { MTLTextureType::Type2DArray } else { ty };
                        let v = if !tm.usage().contains(MTLTextureUsage::PixelFormatView) {
                            // M4DX_TEX_USAGE_NARROW: no alias view without PixelFormatView; copy the
                            // packed texels in from a buffer instead (just as bit-exact).
                            it.end_compute();
                            self.clear_uav_staged(cb, &mut it.sync, up, done, retire, t, &c, first, n.max(1))?;
                            it.sync.held_uav_write();
                            skip = true;
                            None
                        } else { unsafe {
                            tm.newTextureViewWithPixelFormat_textureType_levels_slices(
                                fmt, ty, objc2_foundation::NSRange::new(c.mip as usize, 1), objc2_foundation::NSRange::new(first as usize, n.max(1) as usize))
                        } };
                        match v {
                            Some(v) => {
                                c.view_id = v.gpuResourceID().to_raw();
                                c.comp = wire::M4DX_CLEAR_UINT;
                                up.keep_texture(&self.device, v, done, retire);
                            }
                            None if skip => {}
                            None => {
                                static ONCE: std::sync::Once = std::sync::Once::new();
                                ONCE.call_once(|| eprintln!("m4dx: no {fmt:?} alias view for a uint UAV clear (skipped)"));
                                skip = true;
                            }
                        }
                    }
                    let k = self.device.clear.get_or_init(|| crate::clear::Kernels::new(&self.device));
                    match (k, if skip { None } else { crate::clear::plan(&c, tex.as_deref()) }) {
                        (Ok(k), Some((name, args, grid))) if grid.width > 0 && grid.height > 0 => {
                            let Some(p) = k.pipeline(&self.device, &name) else { return Err("clear kernel") };
                            let (cpu, gpu) = up.alloc(&self.device, args.len() as u64, done, retire).ok_or("upload ring")?;
                            unsafe { std::ptr::copy_nonoverlapping(args.as_ptr(), cpu, args.len()) };
                            let enc = if fold {
                                if it.folds_into() {
                                    fold_noted("clear_uav");
                                }
                                self.transfer_encoder(cb, &mut it)?
                            } else {
                                let enc = new_cenc(cb, "clear_uav").ok_or("no compute encoder")?;
                                it.sync.transfer(ProtocolObject::from_ref(&*enc));
                                enc
                            };
                            enc.setComputePipelineState(&p);
                            self.tset(gpu, 0);
                            enc.setArgumentTable(Some(&self.table));
                            let tg = MTLSize { width: if grid.height > 1 { 8 } else { 64 }, height: if grid.height > 1 { 8 } else { 1 }, depth: 1 };
                            enc.dispatchThreads_threadsPerThreadgroup(grid, tg);
                            it.sync.held_uav_write();
                            if !fold {
                                enc.endEncoding();
                            }
                        }
                        (Err(e), _) => {
                            static ONCE: std::sync::Once = std::sync::Once::new();
                            ONCE.call_once(|| eprintln!("m4dx: {e}"));
                        }
                        _ => {}
                    }
                }
                wire::M4DX_OP_SET_BLEND_FACTOR => {
                    it.blend_factor = read::<wire::m4dx_cmd_blend_factor>(rec)?.rgba;
                    if let Some(e) = &it.enc {
                        crate::calls::n(crate::calls::K::OpState, 1);
                        let b = it.blend_factor;
                        e.setBlendColorRed_green_blue_alpha(b[0], b[1], b[2], b[3]);
                        it.rshadow.blend = Some(b.map(f32::to_bits));
                    }
                }
                wire::M4DX_OP_SET_STENCIL_REF => {
                    let v = read::<wire::m4dx_cmd_set_u32>(rec)?.value;
                    it.stencil_ref = (v, v);
                    if let Some(e) = &it.enc {
                        crate::calls::n(crate::calls::K::OpState, 1);
                        e.setStencilFrontReferenceValue_backReferenceValue(v, v);
                        it.rshadow.stencil = Some((v, v));
                    }
                }
                wire::M4DX_OP_SET_STENCIL_REFS => {
                    let c = read::<wire::m4dx_cmd_stencil_refs>(rec)?;
                    it.stencil_ref = (c.front, c.back);
                    if let Some(e) = &it.enc {
                        crate::calls::n(crate::calls::K::OpState, 1);
                        e.setStencilFrontReferenceValue_backReferenceValue(c.front, c.back);
                        it.rshadow.stencil = Some((c.front, c.back));
                    }
                }
                wire::M4DX_OP_SET_DEPTH_BIAS => {
                    let c = read::<wire::m4dx_cmd_depth_bias>(rec)?;
                    // Applies whatever the bound pipeline's flags say (as native drivers do).
                    it.depth_bias = (c.bias, c.slope, c.clamp);
                    if let Some(e) = &it.enc {
                        crate::calls::n(crate::calls::K::OpState, 1);
                        e.setDepthBias_slopeScale_clamp(c.bias, c.slope, c.clamp);
                        it.rshadow.bias = Some([c.bias.to_bits(), c.slope.to_bits(), c.clamp.to_bits()]);
                    }
                }
                wire::M4DX_OP_RESOLVE => {
                    let c = read::<wire::m4dx_cmd_resolve>(rec)?;
                    it.end_encoder();
                    let (Some(s), Some(d)) = (unsafe { handles::texture(c.src) }, unsafe { handles::texture(c.dst) }) else { return Err("bad resolve") };
                    // Metal resolves colour by averaging and depth by sample 0/min/max only: MIN/MAX
                    // and every depth resolve run as shaders.
                    let mode = c.mode & 0xff;
                    if mode == crate::resolve::MODE_MIN || mode == crate::resolve::MODE_MAX || crate::formats::is_depth(s.mtl.pixelFormat()) {
                        self.encode_shader_resolve(cb, &mut it.sync, up, done, retire, &s, &d, &c)?;
                        bytes = &bytes[size..];
                        continue;
                    }
                    // A region resolves the whole subresource into a transient texture, then copies
                    // the rect (Metal resolves whole attachments only).
                    let region = if c.has_region != 0 {
                        let (w, h) = (s.width.max(1), s.height.max(1));
                        let td = MTLTextureDescriptor::new();
                        unsafe {
                            td.setWidth(w as _);
                            td.setHeight(h as _);
                        }
                        td.setPixelFormat(d.mtl.pixelFormat());
                        td.setStorageMode(MTLStorageMode::Private);
                        td.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead | MTLTextureUsage::PixelFormatView);
                        let t = self.device.mtl.newTextureWithDescriptor(&td).ok_or("resolve temp")?;
                        up.keep_texture(&self.device, t.clone(), done, retire);
                        Some(t)
                    } else {
                        None
                    };
                    let rp = MTL4RenderPassDescriptor::new();
                    let depth = crate::formats::is_depth(s.mtl.pixelFormat());
                    if depth {
                        let a = rp.depthAttachment();
                        a.setTexture(Some(&s.mtl));
                        a.setSlice(c.src_slice as _);
                        a.setLoadAction(MTLLoadAction::Load);
                        a.setStoreAction(MTLStoreAction::StoreAndMultisampleResolve);
                        match &region {
                            Some(t) => a.setResolveTexture(Some(t)),
                            None => {
                                a.setResolveTexture(Some(&d.mtl));
                                a.setResolveLevel(c.dst_mip as _);
                                a.setResolveSlice(c.dst_slice as _);
                            }
                        }
                    } else {
                        // Through views in the resolve format, so sRGB resolves decode and encode.
                        let a = unsafe { rp.colorAttachments().objectAtIndexedSubscript(0) };
                        a.setTexture(Some(&s.attachment(c.format)));
                        a.setSlice(c.src_slice as _);
                        a.setLoadAction(MTLLoadAction::Load);
                        a.setStoreAction(MTLStoreAction::StoreAndMultisampleResolve);
                        let view_fmt = crate::formats::mtl_format(c.format).unwrap_or(d.mtl.pixelFormat());
                        match &region {
                            Some(t) => {
                                let v = if view_fmt != t.pixelFormat() { t.newTextureViewWithPixelFormat(view_fmt).unwrap_or(t.clone()) } else { t.clone() };
                                if !std::ptr::eq(&*v, &**t) {
                                    up.keep_texture(&self.device, v.clone(), done, retire);
                                }
                                a.setResolveTexture(Some(&v))
                            }
                            None => {
                                a.setResolveTexture(Some(&d.attachment(c.format)));
                                a.setResolveLevel(c.dst_mip as _);
                                a.setResolveSlice(c.dst_slice as _);
                            }
                        }
                    }
                    crate::stats::enc_open(cb as *const _ as *const u8 as usize, "R");
                    crate::timestamps::work();
                    let enc = cb.renderCommandEncoderWithDescriptor(&rp).ok_or("no resolve encoder")?;
                    crate::faultlog::pass(cb, &rp, crate::faultlog::Kind::Resolve);
                    crate::passlog::ev(|| "K m".to_string());
                    it.sync.transfer(ProtocolObject::from_ref(&*enc));
                    enc.endEncoding();
                    if let Some(t) = &region {
                        let (sw, sh) = (s.width as i64, s.height as i64);
                        let (l, top) = ((c.rect[0] as i64).clamp(0, sw), (c.rect[1] as i64).clamp(0, sh));
                        let (r, b) = ((c.rect[2] as i64).clamp(l, sw), (c.rect[3] as i64).clamp(top, sh));
                        let (dw, dh) = ((d.width >> c.dst_mip).max(1) as i64, (d.height >> c.dst_mip).max(1) as i64);
                        let (w, h) = ((r - l).min(dw - c.dst_x as i64), (b - top).min(dh - c.dst_y as i64));
                        if w > 0 && h > 0 {
                            let enc = new_cenc(cb, "resolve_copy").ok_or("no compute encoder")?;
                            it.sync.transfer(ProtocolObject::from_ref(&*enc));
                            unsafe {
                                enc.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                                    t, 0, 0, MTLOrigin { x: l as _, y: top as _, z: 0 }, MTLSize { width: w as _, height: h as _, depth: 1 },
                                    &d.mtl, c.dst_slice as _, c.dst_mip as _, MTLOrigin { x: c.dst_x as _, y: c.dst_y as _, z: 0 },
                                );
                            }
                            enc.endEncoding();
                        }
                    }
                }
                wire::M4DX_OP_DISPATCH => {
                    let c = read::<wire::m4dx_cmd_dispatch>(rec)?;
                    it.end_render();
                    self.encode_dispatch(cb, &mut it, up, done, retire, &c)?;
                }
                wire::M4DX_OP_CLEAR_DSV => {
                    let c = read::<wire::m4dx_cmd_clear_dsv>(rec)?;
                    it.end_encoder();
                    if c.has_rect != 0 {
                        self.flush_clears(cb, &mut it);
                    }
                    // A pending clear of the same view with other planes merges into this one.
                    let merged = it.pending_clears.iter().position(|p| matches!(p, PendingClear::Dsv(o) if o.texture == c.texture && o.mip == c.mip && o.slice == c.slice));
                    if c.has_rect == 0 && defer_clears() && merged.is_none() {
                        it.pending_clears.push(PendingClear::Dsv(c));
                    } else if c.has_rect == 0 && defer_clears() {
                        let i = merged.unwrap();
                        if let PendingClear::Dsv(o) = &mut it.pending_clears[i] {
                            if c.flags & 1 != 0 { o.depth = c.depth; }
                            if c.flags & 2 != 0 { o.stencil = c.stencil; }
                            o.flags |= c.flags & 3;
                        }
                    } else if c.has_rect != 0 {
                        self.encode_clear_rect(cb, &mut it.sync, up, done, retire, None, Some(&c))?;
                    } else {
                        self.encode_clear_dsv(cb, &mut it.sync, &c);
                    }
                }
                wire::M4DX_OP_SET_INDEX_BUFFER => {
                    it.ib = read::<wire::m4dx_cmd_set_index_buffer>(rec)?;
                    if it.ib.size == 0 {
                        it.ib.gpu_va = 0; // a null view, its address is ignored
                    }
                }
                wire::M4DX_OP_SET_ROOT_SIGNATURE => {
                    let c = read::<wire::m4dx_cmd_root_handle>(rec)?;
                    let rs = unsafe { handles::rootsig(c.handle) };
                    let r = &mut it.root[(c.compute != 0) as usize];
                    // D3D12 leaves root arguments undefined after a root signature change, but
                    // native drivers keep each argument whose parameter has the same type in both
                    // (constants: the values both hold), and apps rely on it (vkd3d-proton
                    // test_update_descriptor_tables_after_root_signature_change,
                    // test_uninit_root_parameters).
                    // The signature that is set already keeps every argument: nothing to carry over.
                    if !matches!((&r.sig, &rs), (Some(a), Some(b)) if Arc::ptr_eq(a, b)) {
                        let mut data = vec![0; rs.as_ref().map_or(0, |x| x.tlab_size as usize)];
                        if let (Some(old), Some(new)) = (&r.sig, &rs) {
                            for i in 0..old.offsets.len().min(new.offsets.len()) {
                                if old.param_kind(i).map(|k| k.0) != new.param_kind(i).map(|k| k.0) {
                                    continue;
                                }
                                let n = old.param_size(i).min(new.param_size(i));
                                let (a, b) = (old.offsets[i] as usize, new.offsets[i] as usize);
                                if let (Some(src), Some(dst)) = (r.data.get(a..a + n), data.get_mut(b..b + n)) {
                                    dst.copy_from_slice(src);
                                }
                            }
                        }
                        r.data = data;
                    }
                    if let Some((slot, va)) = rs.as_ref().and_then(|x| x.static_table) {
                        r.data[slot as usize..slot as usize + 8].copy_from_slice(&va.to_le_bytes());
                    }
                    r.sig = rs;
                }
                wire::M4DX_OP_SET_DESCRIPTOR_HEAPS => {
                    let c = read::<wire::m4dx_cmd_descriptor_heaps>(rec)?;
                    it.heaps = (c.resource_heap_va, c.sampler_heap_va);
                }
                wire::M4DX_OP_SET_ROOT_TABLE | wire::M4DX_OP_SET_ROOT_DESCRIPTOR => {
                    let c = read::<wire::m4dx_cmd_root_address>(rec)?;
                    it.root[(c.compute != 0) as usize].write(c.index, 0, &c.gpu_va.to_le_bytes());
                }
                wire::M4DX_OP_SET_ROOT_CONSTANTS => {
                    let c = read_partial::<wire::m4dx_cmd_root_constants>(rec);
                    let n = c.count.min(64) as usize;
                    let bytes = unsafe { std::slice::from_raw_parts(c.values.as_ptr() as *const u8, n * 4) };
                    it.root[(c.compute != 0) as usize].write(c.index, c.offset * 4, bytes);
                }
                wire::M4DX_OP_COPY_BUFFER => {
                    let c = read::<wire::m4dx_cmd_copy_buffer>(rec)?;
                    it.end_render();
                    let (Some(d), Some(s)) = (unsafe { handles::buffer(c.dst) }, unsafe { handles::buffer(c.src) }) else { return Err("bad copy buffer") };
                    // ResolveQueryData (unpredicated): the query heap's buffer is written by M4DX's own
                    // passes, which no D3D12 barrier orders: the full rule. Timestamps written
                    // earlier in this command buffer are resolved into it first.
                    // When the copy reads timestamps still waiting for this command buffer's end and
                    // goes to a D3D12 READBACK heap (M4DX_CMD_READBACK_DST), it waits there with them
                    // (timestamps::defer_copy).
                    let unpredicated = h.flags as u32 & wire::M4DX_CMD_UNPREDICATED != 0;
                    let mut deferred = false;
                    // M4DX_TS_MODE=cpu: timestamps owed to the source go to a CPU job (READBACK) or are
                    // materialized into it first (timestamps::cpu_copy).
                    if unpredicated && crate::timestamps::cpu_mode() {
                        let readback = h.flags as u32 & wire::M4DX_CMD_READBACK_DST != 0;
                        // Err(DEFERRED) on a helper thread: the queue thread encodes the chunk instead.
                        let plan = crate::timestamps::cpu_copy(cb, &s, c.src_offset, &d, c.dst_offset, c.size, readback).inspect_err(|_| it.end_encoder())?;
                        match plan {
                            crate::timestamps::CpuPlan::Copy => {}
                            crate::timestamps::CpuPlan::Materialize(m) => {
                                it.end_encoder();
                                m.run(cb)?;
                                it.sync.need_int(MTLStages::Blit, MTLStages::All);
                            }
                            crate::timestamps::CpuPlan::Job(gpu) => {
                                for (so, dso, n) in gpu {
                                    let enc = self.transfer_encoder(cb, &mut it)?;
                                    unsafe { enc.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(&s.mtl, so as _, &d.mtl, dso as _, n as _) };
                                }
                                bytes = &bytes[size..];
                                continue;
                            }
                        }
                    }
                    if unpredicated && crate::timestamps::pending(cb) {
                        if h.flags as u32 & wire::M4DX_CMD_READBACK_DST != 0 {
                            deferred = crate::timestamps::defer_copy(cb, &s, c.src_offset, &d, c.dst_offset, c.size);
                        }
                        if !deferred {
                            it.end_encoder();
                            crate::timestamps::flush(cb)?;
                            it.sync.need_int(MTLStages::Blit, MTLStages::All);
                        }
                    }
                    if !deferred {
                        // A CopyBufferRegion into the range of a deferred ResolveQueryData copy.
                        flush_deferred_overlap(cb, &mut it, d.gpu_va + c.dst_offset, c.size)?;
                        let acc = CopyAccess { src: CopyAccess::range(c.src, c.src_offset, c.size), dst: CopyAccess::range(c.dst, c.dst_offset, c.size) };
                        let enc = if unpredicated { self.transfer_encoder(cb, &mut it)? } else { self.copy_encoder(cb, &mut it, acc)? };
                        unsafe { enc.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(&s.mtl, c.src_offset as _, &d.mtl, c.dst_offset as _, c.size as _) };
                        crate::passlog::ev(|| format!("Tb {} {} {} {:x}", c.size, s.mtl.storageMode().0, d.mtl.storageMode().0, h.flags));
                    }
                }
                wire::M4DX_OP_COPY_BUFFER_TO_TEXTURE => {
                    let c = read::<wire::m4dx_cmd_copy_buffer_to_texture>(rec)?;
                    it.end_render();
                    let (Some(t), Some(s)) = (unsafe { handles::texture(c.dst) }, unsafe { handles::buffer(c.src) }) else { return Err("bad copy texture") };
                    if !sub_ok(&t, c.mip, c.slice) {
                        bytes = &bytes[size..];
                        continue;
                    }
                    if crate::env_flags::trace() {
                        eprintln!(
                            "m4dx: copy b2t src={:x} off={} pitch={} rows={} size={}x{}x{} -> tex={:x} {:?} mip={} slice={} at {},{},{} buflen={}",
                            c.src, c.src_offset, c.row_pitch, c.rows_per_image, c.w, c.hgt, c.d, c.dst, t.mtl.pixelFormat(), c.mip, c.slice, c.x, c.y, c.z, s.mtl.length()
                        );
                    }
                    if crate::env_flags::verify_copies() {
                        let len = c.row_pitch as usize * c.rows_per_image.max(1) as usize;
                        if c.src_offset as usize + len <= s.mtl.length() as usize {
                            let src = unsafe { std::slice::from_raw_parts((s.mtl.contents().as_ptr() as *const u8).add(c.src_offset as usize), len) };
                            VERIFY.lock().unwrap().push((t.clone(), src.to_vec(), c));
                        }
                    }
                    // D24 depth is stored as float32 (Apple GPUs have no 24-bit depth): convert D3D's
                    // UNORM24-in-32-bits source into scratch memory and copy from there.
                    let mut scratch = None;
                    if c.plane == 0 && matches!(t.dxgi_format, 44 | 45) {
                        let k = self.device.clear.get_or_init(|| crate::clear::Kernels::new(&self.device));
                        let k = k.as_ref().map_err(|_| "kernels")?;
                        let p = k.pipeline(&self.device, "f32_from_d24").ok_or("d24 kernel")?;
                        let len = c.row_pitch as u64 * c.rows_per_image.max(1) as u64 * c.d.max(1) as u64;
                        let (buf, off) = up.scratch(&self.device, len, done, retire).ok_or("scratch")?;
                        let mut args = Vec::with_capacity(24);
                        args.extend_from_slice(&(s.gpu_va + c.src_offset as u64).to_le_bytes());
                        args.extend_from_slice(&(buf.gpuAddress() + off as u64).to_le_bytes());
                        args.extend_from_slice(&(c.row_pitch / 4).to_le_bytes());
                        args.extend_from_slice(&(c.row_pitch * c.rows_per_image.max(1) / 4).to_le_bytes());
                        let (cpu, gpu) = up.alloc(&self.device, args.len() as u64, done, retire).ok_or("upload ring")?;
                        unsafe { std::ptr::copy_nonoverlapping(args.as_ptr(), cpu, args.len()) };
                        let enc = self.transfer_encoder(cb, &mut it)?;
                        enc.setComputePipelineState(&p);
                        self.tset(gpu, 0);
                        enc.setArgumentTable(Some(&self.table));
                        enc.dispatchThreads_threadsPerThreadgroup(
                            MTLSize { width: c.w as _, height: c.hgt.max(1) as _, depth: c.d.max(1) as _ },
                            MTLSize { width: 8, height: 8, depth: 1 },
                        );
                        scratch = Some((buf, off as u64));
                    }
                    let (src_buf, src_off): (&ProtocolObject<dyn MTLBuffer>, u64) = match &scratch {
                        Some((b, o)) => (b, *o),
                        None => (&s.mtl, c.src_offset as u64),
                    };
                    // Through a conversion kernel's scratch memory: the full rule (transfer_encoder).
                    // The source is read only: the whole buffer (reads never conflict with reads).
                    let acc = CopyAccess { src: CopyAccess::handles(c.src, c.dst).src, dst: CopyAccess::sub(c.dst, c.mip, c.slice, c.plane) };
                    let enc = if scratch.is_some() { self.transfer_encoder(cb, &mut it)? } else { self.copy_encoder(cb, &mut it, acc)? };
                    unsafe {
                        enc.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin_options(
                            src_buf,
                            src_off as _,
                            c.row_pitch as _,
                            (c.row_pitch as u64 * c.rows_per_image.max(1) as u64) as _,
                            MTLSize { width: c.w as _, height: c.hgt.max(1) as _, depth: c.d.max(1) as _ },
                            &t.mtl,
                            c.slice as _,
                            c.mip as _,
                            MTLOrigin { x: c.x as _, y: c.y as _, z: c.z as _ },
                            plane_option(&t, c.plane),
                        )
                    };
                }
                // Barriers are hints; hazards are tracked by the layer (P5). The reference
                // interpreter puts a full queue barrier in front of every encoder instead.
                wire::M4DX_OP_BARRIER => {
                    let c = read::<wire::m4dx_cmd_barrier>(rec)?;
                    crate::passlog::ev(|| format!("B {:x} {:x} {:x}", c.texture, c.state_before, c.state_after));
                    // A transition of the open previous pass's attachments ends it. Barriers without a
                    // resource (UAV, aliasing; both are texture 0 in v27 captures) don't: nothing ran
                    // since the pass's draws, which wrote only its attachments unless they may have
                    // written UAVs (adopt_carry then follows Sync::in_pass), and the barrier goes into
                    // the continued pass as a queue barrier against earlier encoders.
                    if let Some(k) = &it.carry {
                        if c.texture != 0 && attachments(Some(&k.rts)).contains(&c.texture) {
                            it.end_carry();
                        }
                    }
                    // Into UNORDERED_ACCESS (or a UAV barrier after draws that read UAVs): this list's draws may write
                    // what the open pass's draws read at other pixels or in the vertex shader. As for a transition
                    // kept in the pass that opened here: the first draw that may write UAVs ends it.
                    if let Some(k) = &mut it.carry {
                        if uav_writable(c.state_after) && !k.uav && (c.texture != 0 || k.uav_any) && barrier_mode() == 0 && pass_war() {
                            crate::passlog::ev(|| format!("pw a {:x} {:x} {}", c.texture, c.state_before, k.uav_any as u8));
                            k.war_due = true;
                        }
                        if c.state_before & 0x8 != 0 && k.uav && c.texture != 0 && pass_war() {
                            k.uav_out.push(c.texture);
                        }
                    }
                    let sub = if rec.len() >= size_of::<wire::m4dx_cmd_barrier_ext>() { read::<wire::m4dx_cmd_barrier_ext>(rec)?.subresource } else { u32::MAX };
                    if it.rts.as_ref().is_some_and(|r| binds(r, c.texture) && (it.rebound || it.enc.is_some() && leaves_attachment(r, &c, sub))) {
                        it.end_render();
                    }
                    // A UAV barrier inside a render pass none of whose draws so far accessed UAVs from
                    // vertex-side stages: only fragment work of the pass can be on either side of it
                    // until a draw whose vertex-side stages access UAVs, which ends the pass first
                    // (`hold_uav`, prepare_draw). Its vertex-side wait stays deferred instead of
                    // ending the pass, and the fragment side goes into the pass (Sync::in_pass) only
                    // when a draw follows in it (`in_pass_due`): barriers at the end of a pass, before
                    // a dispatch, copy or clear, go to the next encoder as before.
                    let hold = it.enc.is_some() && !it.pass_geo_access && Sync::uav_barrier(c.texture, c.state_before, c.state_after) && uav_in_pass();
                    // M4DX_PASS_KEEP=1: a transition no draw of the open pass can depend on inside it
                    // (Interp::keep_ok) that Sync::in_pass would end the pass for doesn't end it. It stays
                    // pending (`keep_due`) and goes into the pass at its next draw (Sync::keep_in_pass, in
                    // prepare_draw), so a pass that ends anyway takes no barrier inside it; anything that
                    // ends the pass first hands it to the next encoder as before. Not where
                    // M4DX_INPASS_SPLIT wants the split.
                    let keep = it.enc.is_some() && pass_keep() && it.keep_ok(&c) && !it.inpass_split();
                    if it.enc.is_some() && it.pass_uav && c.state_before & 0x8 != 0 && c.texture != 0 && pass_war() {
                        it.uav_out.push(c.texture);
                    }
                    let recent = it.sync.geo_recent;
                    it.sync.partial = sub != u32::MAX;
                    it.sync.barrier(c.texture, c.state_before, c.state_after);
                    if hold && it.sync.geo_recent != recent {
                        it.hold_uav = true;
                        it.in_pass_due = true;
                        it.sync.geo_recent = recent;
                        // With a kept transition pending, both go into the pass together (keep_in_pass): the UAV barrier's own
                        // rule then has to come along, a later draw that writes what an earlier one read ends the pass.
                        it.keep_war |= it.keep_due && it.pass_uav_any && (inpass_split() || pass_war());
                        crate::passlog::ev(|| "h".to_string());
                    } else if it.enc.is_some() && it.keep_due && keep {
                        // More kept transitions after one already pending.
                        it.keep_war |= c.state_after & 0x8 != 0;
                        crate::passlog::ev(|| "kd".to_string());
                    } else if it.enc.is_some() && it.keep_due {
                        // A transition that can't be kept after one that is pending: the pass ends, and the
                        // next encoder takes both.
                        it.end_render();
                    } else if it.enc.is_some() {
                        let split = it.inpass_split();
                        if it.sync.in_pass(ProtocolObject::from_ref(&**it.enc.as_ref().unwrap()), split) {
                            it.inpass_kept("b");
                            it.in_pass_due = false;
                            it.geo_war |= pass_war() && c.texture != 0 && uav_writable(c.state_after) && state_stages(c.state_before).intersects(MTLStages::Vertex);
                        } else if keep {
                            it.keep_due = true;
                            it.keep_war = c.state_after & 0x8 != 0;
                            crate::passlog::ev(|| "kd".to_string());
                        } else {
                            it.end_render();
                        }
                    }
                    if c.texture != 0 && crate::rtc::on() {
                        self.rtc_barrier(cb, &mut it, &c, rec)?;
                    }
                }
                wire::M4DX_OP_DISCARD => {
                    // A predicated discard may not happen: ignored.
                    if crate::discard::mode() != 0 && !it.predicate_skip {
                        let c = read::<wire::m4dx_cmd_discard>(rec)?;
                        crate::passlog::ev(|| format!("Z {:x} {} {}", c.texture, c.kind, if c.mip == wire::M4DX_DISCARD_ALL { "all".to_string() } else { format!("{}/{}/{}", c.mip, c.slice, c.planes) }));
                        // The open pass (or the previous list's, still open) may draw into its
                        // attachments after this: they aren't undefined, but may need no store.
                        let mut open = if it.enc.is_some() { attachments(it.rts.as_ref()) } else { Vec::new() };
                        if let Some(k) = &mut it.carry {
                            open.extend(attachments(Some(&k.rts)));
                            k.dstore.iter_mut().for_each(|p| p.on_discard(&c));
                        }
                        it.dstore.iter_mut().for_each(|p| p.on_discard(&c));
                        it.undef.record(&c, &open);
                    }
                }
                wire::M4DX_OP_UPSCALE => {
                    // DLSS from M4DX's nvngx.dll: Metal's temporal scaler encodes encoders of its own into `cb`, with no
                    // barriers. Like the ExecuteCommandLists barrier, all earlier work before it and it before all later
                    // work: `pre` (any input copies, one full barrier) here, and upscale::encode closes it and adds one
                    // sync encoder after the scaler (with the output copy, if any).
                    let c = read::<wire::m4dx_cmd_upscale>(rec)?;
                    it.end_encoder();
                    if !it.predicate_skip {
                        // Encoded once per call of the game: twice, or in a buffer that is never committed, and the scaler takes a
                        // history nobody wrote.
                        if !sink.keeps() {
                            return Err(DEFERRED);
                        }
                        let pre = new_cenc(cb, "fx_pre").ok_or("no compute encoder")?;
                        it.sync.transfer(ProtocolObject::from_ref(&*pre));
                        crate::upscale::open_sync(&pre);
                        crate::passlog::ev(|| format!("FX {} {}x{} -> {}x{}", c.feature, c.in_w, c.in_h, c.out_w, c.out_h));
                        match crate::upscale::encode(&self.device, cb, &c, &pre) {
                            Ok(used) => up.scalers.extend(used.map(|u| (u, retire))),
                            Err(e) => crate::upscale::warn(e),
                        }
                    }
                }
                wire::M4DX_OP_NOP => {}
                _ => return Err("unknown command"),
            }
            if let Some((ptr, gpu, n, stride, kind)) = emu_indirect {
                cur = sink.split(&cur, true)?;
                (done, retire) = sink.window();
                it.hold_counters(up, retire);
                up.hold(gpu, retire); // read below, between the draws' own uploads
                if let Some((_, gpu, ..)) = &emu_roots {
                    up.hold(*gpu, retire);
                }
                let emu = it.pipeline.as_ref().and_then(|p| p.emu);
                for i in 0..n as usize {
                    let w = |k: usize| unsafe { std::ptr::read_volatile((ptr as *const u8).add(i * stride as usize + k * 4) as *const u32) };
                    let Some(emu) = emu else { break };
                    it.so_draw = (w(0), w(1));
                    if let Some((roots, _, ts, patches)) = &emu_roots {
                        let args = unsafe { std::slice::from_raw_parts(roots.add(i * *ts as usize), *ts as usize) };
                        patch_root(&mut it.root[0].data, args, patches);
                    }
                    #[cfg(test)]
                    tests::EMU_ROOTS.lock().unwrap().push(it.root[0].data.clone());
                    if !self.prepare_draw(&cur, &mut it, up, done, retire) {
                        break;
                    }
                    if kind == wire::M4DX_INDIRECT_DRAW_INDEXED {
                        let ib = it.ib;
                        let mut indexed = Some((index_is_32(ib.format), ib.gpu_va, w(2), w(3) as i32));
                        if ib.gpu_va == 0 {
                            // As for DRAW_INDEXED. The object shader reads the indices itself, without a length.
                            let bytes = w(0) as u64 * 4;
                            let Some((cpu, gpu)) = up.alloc(&self.device, bytes, done, retire) else { continue };
                            unsafe { std::ptr::write_bytes(cpu, 0, bytes as usize) };
                            indexed = Some((true, gpu, 0, w(3) as i32));
                        }
                        self.emu_draw(&cur, &mut it, up, done, retire, emu, indexed, w(0), w(1), 0, w(4))?;
                    } else {
                        self.emu_draw(&cur, &mut it, up, done, retire, emu, None, w(0), w(1), w(2), w(3))?;
                    }
                }
                // Zero again, as after any ExecuteIndirect that changes them.
                if let Some((.., patches)) = &emu_roots {
                    zero_root(&mut it.root[0].data, patches);
                }
            }
            if let Some((ptr, op)) = predicate {
                // Slow path: one GPU round trip per SetPredication (logged once).
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| eprintln!("m4dx: SetPredication waits for the GPU (slow path)"));
                let next = sink.split(&cur, true)?;
                let v = unsafe { std::ptr::read_volatile(ptr) };
                // D3D12_PREDICATION_OP_EQUAL_ZERO (0) skips when the value is 0; NOT_EQUAL_ZERO (1) when it isn't.
                it.predicate_skip = if op == 0 { v == 0 } else { v != 0 };
                cur = next;
                (done, retire) = sink.window();
                it.hold_counters(up, retire);
            }
            if !it.undef.is_empty() {
                it.undef.after_op(h.op as u32, rec);
            }
            // A draw after a discard of an attachment of its pass: the pass must store it again.
            if !it.dstore.is_empty() && !crate::discard::no_texture_access(h.op as u32) {
                it.dstore.iter_mut().for_each(|p| p.discarded = false);
            }
            bytes = &bytes[size..];
        }
        if let Some((op, t)) = op_start {
            crate::stats::op_time(op, t.elapsed().as_nanos() as u64);
        }
        it.op = crate::stats::PASS_END_LIST;
        it.pos = base + index;
        // M4DX_PASS_KEEP: a list with nothing but state, barriers and discards (nothing ended the previous
        // list's carried pass) hands that pass on to the next list unchanged, with its own barriers in the
        // SyncTail: as if they were recorded at the start of the next list (adopt_carry applies them, or the
        // pass ends there). Only with a tail: without one the list's leftover barrier would need an encoder
        // of its own (encode_tail_barrier) while the pass is still open.
        let mut handed = false;
        if pass_keep_list() && tail.is_some() && it.carry.is_some() && it.enc.is_none() && it.cenc.is_none() && it.pending_clears.is_empty() {
            if let Some(slot) = carry.as_deref_mut() {
                *slot = it.carry.take();
                handed = pass_war();
                crate::passlog::ev(|| "k p".to_string());
            }
        }
        it.end_carry();
        if let Some(slot) = carry {
            if it.enc.is_some() && crate::passlog::on() {
                if let Some(why) = it.carry_block() {
                    crate::passlog::ev(|| format!("kn {why}"));
                }
            }
            if it.can_carry() {
                it.end_compute();
                let none: wire::m4dx_cmd_set_render_targets = unsafe { std::mem::zeroed() };
                // With a tail, the carried pass keeps only what its end needs (the producer barrier);
                // the rest of the list's barrier state goes on in the tail. A held UAV barrier's
                // vertex-side wait (end_render) goes there too.
                let sync = if tail.is_some() {
                    if it.hold_uav {
                        it.sync.geo_wait |= state_stages(0x8);
                    }
                    let mut k = Sync { pending: [None, None], geo_wait: MTLStages::empty(), uav_access: MTLStages::empty(), rr: it.sync.rr, ..Sync::default() };
                    k.producer = std::mem::replace(&mut it.sync.producer, MTLStages::empty());
                    k.geo_pass = std::mem::take(&mut it.sync.geo_pass);
                    k.geo_drawn = std::mem::take(&mut it.sync.geo_drawn);
                    k
                } else {
                    std::mem::take(&mut it.sync)
                };
                *slot = Some(Carry {
                    enc: it.enc.take().unwrap(),
                    rts: it.rts.unwrap_or(none),
                    rt_size: it.rt_size,
                    pass_mask: it.pass_mask,
                    sync,
                    uav: it.pass_uav,
                    geo_uav: it.pass_geo_uav,
                    geo_access: it.pass_geo_access,
                    uav_any: it.pass_uav_any,
                    war: it.inpass_war.take(),
                    hold_uav: std::mem::take(&mut it.hold_uav),
                    keep_due: std::mem::take(&mut it.keep_due),
                    keep_war: std::mem::take(&mut it.keep_war),
                    war_due: false,
                    geo_war: std::mem::take(&mut it.geo_war),
                    uav_out: std::mem::take(&mut it.uav_out),
                    geo_again: std::mem::take(&mut it.geo_again),
                    draws: it.pl_draws,
                    dstore: std::mem::take(&mut it.dstore),
                    held: it.held.take(),
                    stamped: std::mem::take(&mut it.stamped),
                });
                crate::passlog::ev(|| "k".to_string());
            }
        }
        // M4DX_CLEAR_FOLD=l: clears still pending (no encoder open: a clear ends it, and a pass flushes them)
        // go on to the next list of the call, with this list's later barriers in the SyncTail.
        if let Some((slot, true)) = clears.as_mut() {
            if !it.pending_clears.is_empty() && it.enc.is_none() && it.cenc.is_none() && tail.is_some() {
                crate::stats::count(crate::stats::CLEARS_CARRIED, it.pending_clears.len() as u64);
                crate::passlog::ev(|| format!("kc {}", it.pending_clears.len()));
                **slot = std::mem::take(&mut it.pending_clears);
            }
        }
        let t = timing.then(std::time::Instant::now);
        it.end_encoder();
        self.flush_clears(&cur, &mut it);
        // D3D12 barriers recorded after the list's last encoder took its barrier (typically after its
        // last draw, dispatch or copy) order the next lists. With a SyncTail (queue mode, tail_wanted)
        // the next list of the call adopts the pending barrier, and the next call starts with its
        // ExecuteCommandLists barrier. A carried render pass hands them to the next list (`Carry`, then
        // adopt_carry / end_carry); otherwise they are issued here, in every encode mode, since the next
        // list (encoded at Close, possibly before this one) can't know.
        if let Some(slot) = tail {
            let recent = (it.sync.geo_recent, it.sync.recent_other);
            let mut t = it.sync.take_tail();
            if handed {
                t.recent = recent;
            }
            *slot = Some(t);
        } else if let Some((after, before)) = it.sync.tail() {
            encode_tail_barrier(&cur, after, before);
        }
        if let Some(t) = t {
            crate::stats::op_time(crate::stats::OP_LIST_END, t.elapsed().as_nanos() as u64);
        }
        if let Some(e) = ecl {
            e.undef = std::mem::take(&mut it.undef);
            e.scan = std::mem::take(&mut it.scan);
            e.base = base + index;
        }
        Ok(cur)
    }

    /// Encodes the pending clears as passes of their own, in recording order.
    fn flush_clears(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp) {
        if it.pending_clears.is_empty() {
            return;
        }
        it.end_encoder();
        if clear_batch() && it.pending_clears.len() > 1 {
            let list = std::mem::take(&mut it.pending_clears);
            self.encode_clears_batched(cb, &mut it.sync, list);
            return;
        }
        for p in std::mem::take(&mut it.pending_clears) {
            match p {
                PendingClear::Rtv(c) => self.encode_clear_rtv(cb, &mut it.sync, &c),
                PendingClear::Dsv(c) => self.encode_clear_dsv(cb, &mut it.sync, &c),
            }
        }
    }

    fn encode_clear_rtv(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, sync: &mut Sync, c: &wire::m4dx_cmd_clear_rtv) {
        let Some(tex) = (unsafe { handles::texture(c.texture) }) else { return };
        if !rt_ok(&tex, c.mip, c.slice) {
            return;
        }
        let rp = MTL4RenderPassDescriptor::new();
        let att = unsafe { rp.colorAttachments().objectAtIndexedSubscript(0) };
        att.setTexture(Some(&tex.attachment(c.dxgi_format)));
        att.setLevel(c.mip as _);
        set_layer(&att, &tex, c.slice);
        att.setLoadAction(MTLLoadAction::Clear);
        att.setStoreAction(MTLStoreAction::Store);
        let v = crate::formats::clear_color(att.texture().map_or(MTLPixelFormat::Invalid, |t| t.pixelFormat()), c.rgba);
        att.setClearColor(MTLClearColor { red: v[0], green: v[1], blue: v[2], alpha: v[3] });
        crate::stats::enc_open(cb as *const _ as *const u8 as usize, "R");
        crate::timestamps::work();
        let Some(enc) = cb.renderCommandEncoderWithDescriptor(&rp) else { return };
        crate::faultlog::pass(cb, &rp, crate::faultlog::Kind::Clear);
        crate::passlog::ev(|| format!("K c {:x}:{}:{}:{} {}x{}", c.texture, c.mip, c.slice, att.texture().map_or(0, |t| t.pixelFormat().0), tex.width >> c.mip, tex.height >> c.mip));
        sync.pass(ProtocolObject::from_ref(&*enc), &[c.texture]);
        sync.end(ProtocolObject::from_ref(&*enc), Sync::RENDER);
        enc.endEncoding();
    }

    /// A clear limited to one rect (colour or depth/stencil): a scissored full-screen triangle.
    fn encode_clear_rect(
        &self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, sync: &mut Sync, up: &mut UploadRing, done: u64, retire: u64, rtv: Option<&wire::m4dx_cmd_clear_rtv>,
        dsv: Option<&wire::m4dx_cmd_clear_dsv>,
    ) -> Result<(), &'static str> {
        let rc = match self.device.rect_clear.get_or_init(|| crate::clear::RectClears::new(&self.device)) {
            Ok(rc) => rc,
            Err(e) => {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| eprintln!("m4dx: {e}"));
                return Ok(());
            }
        };
        let (handle, mip, slice, rect) = match (rtv, dsv) {
            (Some(c), _) => (c.texture, c.mip, c.slice, c.rect),
            (_, Some(c)) => (c.texture, c.mip, c.slice, c.rect),
            _ => return Ok(()),
        };
        let Some(tex) = (unsafe { handles::texture(handle) }) else { return Ok(()) };
        if !rt_ok(&tex, mip, slice) {
            return Ok(());
        }
        let (w, h) = ((tex.width >> mip).max(1) as i32, (tex.height >> mip).max(1) as i32);
        let (x0, y0, x1, y1) = (rect.left.clamp(0, w), rect.top.clamp(0, h), rect.right.clamp(0, w), rect.bottom.clamp(0, h));
        if x1 <= x0 || y1 <= y0 {
            return Ok(());
        }
        let samples = tex.mtl.sampleCount();
        let rp = MTL4RenderPassDescriptor::new();
        let (pipeline, depth_state, stencil_ref, args) = if let Some(c) = rtv {
            let att_tex = tex.attachment(c.dxgi_format);
            let fmt = att_tex.pixelFormat();
            let att = unsafe { rp.colorAttachments().objectAtIndexedSubscript(0) };
            att.setTexture(Some(&att_tex));
            att.setLevel(mip as _);
            set_layer(&att, &tex, slice);
            att.setLoadAction(MTLLoadAction::Load);
            att.setStoreAction(MTLStoreAction::Store);
            let p = rc.pipeline(&self.device, fmt, MTLPixelFormat::Invalid, MTLPixelFormat::Invalid, samples).ok_or("rect clear pipeline")?;
            (p, None, 0, crate::clear::rect_args(crate::formats::clear_color(fmt, c.rgba), crate::formats::component_kind(fmt) == 'i', 0.0))
        } else {
            let c = dsv.unwrap();
            let fmt = tex.mtl.pixelFormat();
            let has_stencil = fmt == MTLPixelFormat::Depth32Float_Stencil8;
            let da = rp.depthAttachment();
            da.setTexture(Some(&tex.mtl));
            da.setLevel(mip as _);
            da.setSlice(slice as _);
            da.setLoadAction(MTLLoadAction::Load);
            da.setStoreAction(MTLStoreAction::Store);
            if has_stencil {
                let sa = rp.stencilAttachment();
                sa.setTexture(Some(&tex.mtl));
                sa.setLevel(mip as _);
                sa.setSlice(slice as _);
                sa.setLoadAction(MTLLoadAction::Load);
                sa.setStoreAction(MTLStoreAction::Store);
            }
            let stencil_fmt = if has_stencil { fmt } else { MTLPixelFormat::Invalid };
            let p = rc.pipeline(&self.device, MTLPixelFormat::Invalid, fmt, stencil_fmt, samples).ok_or("rect clear pipeline")?;
            let ds = rc.depth_state(&self.device, c.flags & 1 != 0, has_stencil && c.flags & 2 != 0).ok_or("rect clear depth state")?;
            // Clamped here: a triangle outside [0, 1] would be clipped and clear nothing.
            (p, Some(ds), c.stencil, crate::clear::rect_args([0.0; 4], false, c.depth.clamp(0.0, 1.0)))
        };
        let (cpu, gpu) = up.alloc(&self.device, args.len() as u64, done, retire).ok_or("upload ring")?;
        unsafe { std::ptr::copy_nonoverlapping(args.as_ptr(), cpu, args.len()) };
        crate::stats::enc_open(cb as *const _ as *const u8 as usize, "R");
        crate::timestamps::work();
        let Some(enc) = cb.renderCommandEncoderWithDescriptor(&rp) else { return Ok(()) };
        crate::faultlog::pass(cb, &rp, crate::faultlog::Kind::Clear);
        crate::passlog::ev(|| "K x".to_string());
        sync.pass(ProtocolObject::from_ref(&*enc), &[handle]);
        enc.setRenderPipelineState(&pipeline);
        if let Some(ds) = &depth_state {
            enc.setDepthStencilState(Some(ds));
            enc.setStencilReferenceValue(stencil_ref);
        }
        enc.setViewport(MTLViewport { originX: 0.0, originY: 0.0, width: w as f64, height: h as f64, znear: 0.0, zfar: 1.0 });
        enc.setScissorRect(MTLScissorRect { x: x0 as _, y: y0 as _, width: (x1 - x0) as _, height: (y1 - y0) as _ });
        self.tset(gpu, 0);
        enc.setArgumentTable_atStages(&self.table, MTLRenderStages::Vertex | MTLRenderStages::Fragment);
        unsafe { enc.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3) };
        sync.end(ProtocolObject::from_ref(&*enc), Sync::RENDER);
        enc.endEncoding();
        Ok(())
    }

    /// ClearUnorderedAccessViewUint through a packed-integer alias on a texture without
    /// PixelFormatView (M4DX_TEX_USAGE_NARROW): fills one slice of the cleared rect with the packed
    /// texel in a scratch buffer (the buffer clear kernel), then copies it into every cleared slice
    /// (array layers, or depth slices of a 3D texture) of the mip. Buffer-to-texture copies write the
    /// bytes as they are, whatever the texture's format.
    #[allow(clippy::too_many_arguments)]
    fn clear_uav_staged(
        &self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, sync: &mut Sync, up: &mut UploadRing, done: u64, retire: u64, t: &crate::device::Texture,
        c: &wire::m4dx_cmd_clear_uav, first: u32, n: u32,
    ) -> Result<(), &'static str> {
        let e = c.elem_bytes;
        let (w, h, d) = ((t.width >> c.mip).max(1), (t.height >> c.mip).max(1), (t.depth >> c.mip).max(1));
        // The clear rect, clamped to the mip as clear::plan does.
        let (ox, oy, w, h) = if c.rect_w > 0 {
            let x0 = (c.x.max(0) as u32).min(w);
            let y0 = (c.y.max(0) as u32).min(h);
            let x1 = (c.x.max(0) as u32).saturating_add(c.rect_w).min(w);
            let y1 = (c.y.max(0) as u32).saturating_add(c.rect_h).min(h);
            (x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0))
        } else {
            (0, 0, w, h)
        };
        if w == 0 || h == 0 {
            return Ok(());
        }
        let three_d = t.ty == MTLTextureType::Type3D;
        let (first, n) = if three_d { (c.first_slice.min(d - 1), if c.slices == 0 { d - c.first_slice.min(d - 1) } else { c.slices.min(d - c.first_slice.min(d - 1)) }) } else { (first, n) };
        let pitch = w as u64 * e as u64;
        let image = (pitch * h as u64).next_multiple_of(4);
        let (buf, off) = up.scratch(&self.device, image, done, retire).ok_or("scratch")?;
        let mut fill = *c;
        fill.texture = 0;
        fill.buffer_va = buf.gpuAddress() + off;
        fill.buffer_size = image;
        let k = self.device.clear.get_or_init(|| crate::clear::Kernels::new(&self.device));
        let (Ok(k), Some((name, args, grid))) = (k, crate::clear::plan(&fill, None)) else { return Err("clear kernel") };
        let p = k.pipeline(&self.device, &name).ok_or("clear kernel")?;
        let (cpu, gpu) = up.alloc(&self.device, args.len() as u64, done, retire).ok_or("upload ring")?;
        unsafe { std::ptr::copy_nonoverlapping(args.as_ptr(), cpu, args.len()) };
        let enc = new_cenc(cb, "clear_uav_stage").ok_or("no compute encoder")?;
        sync.transfer(ProtocolObject::from_ref(&*enc));
        enc.setComputePipelineState(&p);
        self.tset(gpu, 0);
        enc.setArgumentTable(Some(&self.table));
        enc.dispatchThreads_threadsPerThreadgroup(grid, MTLSize { width: 64, height: 1, depth: 1 });
        enc.endEncoding();
        let enc = new_cenc(cb, "clear_uav_stage2").ok_or("no compute encoder")?;
        full_barrier(ProtocolObject::from_ref(&*enc));
        for i in 0..n {
            let (slice, z) = if three_d { (0, first + i) } else { (first + i, 0) };
            unsafe {
                enc.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                    &buf, off as _, pitch as _, image as _, MTLSize { width: w as _, height: h as _, depth: 1 }, &t.mtl, slice as _, c.mip as _,
                    MTLOrigin { x: ox as _, y: oy as _, z: z as _ },
                );
            }
        }
        enc.endEncoding();
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| eprintln!("m4dx: uint UAV clear of a float texture without PixelFormatView: staged through a buffer (M4DX_TEX_USAGE_NARROW)"));
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_shader_resolve(
        &self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, sync: &mut Sync, up: &mut UploadRing, done: u64, retire: u64, s: &crate::device::Texture, d: &crate::device::Texture,
        c: &wire::m4dx_cmd_resolve,
    ) -> Result<(), &'static str> {
        let rs = match self.device.resolves.get_or_init(|| crate::resolve::Resolves::new(&self.device)) {
            Ok(r) => r,
            Err(e) => {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| eprintln!("m4dx: {e}"));
                return Ok(());
            }
        };
        if !rt_ok(d, c.dst_mip, c.dst_slice) || !sub_ok(s, 0, c.src_slice) {
            return Ok(());
        }
        let depth = crate::formats::is_depth(d.mtl.pixelFormat());
        let (mode, stencil) = (c.mode & 0xff, c.mode & crate::resolve::STENCIL_PLANE != 0 && d.mtl.pixelFormat() == MTLPixelFormat::Depth32Float_Stencil8);
        let (src, dst) = if stencil {
            let v = s.mtl.newTextureViewWithPixelFormat(MTLPixelFormat::X32_Stencil8).ok_or("stencil view")?;
            up.keep_texture(&self.device, v.clone(), done, retire);
            (v, d.mtl.0.clone())
        } else if depth {
            (s.mtl.0.clone(), d.mtl.0.clone())
        } else {
            (s.attachment(c.format), d.attachment(c.format))
        };
        let array = s.mtl.textureType() == MTLTextureType::Type2DMultisampleArray;
        let pipeline = rs.pipeline(&self.device, dst.pixelFormat(), array, stencil).ok_or("resolve pipeline")?;
        let (dw, dh) = ((d.width >> c.dst_mip).max(1) as i32, (d.height >> c.dst_mip).max(1) as i32);
        let (sw, sh) = (s.width as i32, s.height as i32);
        let ((l, t, r, b), (dx, dy)) = if c.has_region != 0 {
            let (l, t) = (c.rect[0].clamp(0, sw), c.rect[1].clamp(0, sh));
            ((l, t, c.rect[2].clamp(l, sw), c.rect[3].clamp(t, sh)), (c.dst_x as i32, c.dst_y as i32))
        } else {
            ((0, 0, sw, sh), (0, 0))
        };
        let (w, h) = ((r - l).min(dw - dx), (b - t).min(dh - dy));
        if w <= 0 || h <= 0 {
            return Ok(());
        }
        let rp = MTL4RenderPassDescriptor::new();
        if depth {
            let da = rp.depthAttachment();
            da.setTexture(Some(&dst));
            da.setLevel(c.dst_mip as _);
            da.setSlice(c.dst_slice as _);
            da.setLoadAction(MTLLoadAction::Load);
            da.setStoreAction(MTLStoreAction::Store);
            if dst.pixelFormat() == MTLPixelFormat::Depth32Float_Stencil8 {
                let sa = rp.stencilAttachment();
                sa.setTexture(Some(&dst));
                sa.setLevel(c.dst_mip as _);
                sa.setSlice(c.dst_slice as _);
                sa.setLoadAction(MTLLoadAction::Load);
                sa.setStoreAction(MTLStoreAction::Store);
            }
        } else {
            let att = unsafe { rp.colorAttachments().objectAtIndexedSubscript(0) };
            att.setTexture(Some(&dst));
            att.setLevel(c.dst_mip as _);
            set_layer(&att, d, c.dst_slice);
            att.setLoadAction(MTLLoadAction::Load);
            att.setStoreAction(MTLStoreAction::Store);
        }
        let args = crate::resolve::args(&src, (l - dx, t - dy), mode, c.src_slice);
        let (cpu, gpu) = up.alloc(&self.device, args.len() as u64, done, retire).ok_or("upload ring")?;
        unsafe { std::ptr::copy_nonoverlapping(args.as_ptr(), cpu, args.len()) };
        crate::stats::enc_open(cb as *const _ as *const u8 as usize, "R");
        crate::timestamps::work();
        let Some(enc) = cb.renderCommandEncoderWithDescriptor(&rp) else { return Ok(()) };
        crate::faultlog::pass(cb, &rp, crate::faultlog::Kind::Clear);
        crate::passlog::ev(|| "K x".to_string());
        sync.transfer(ProtocolObject::from_ref(&*enc));
        enc.setRenderPipelineState(&pipeline);
        if depth {
            enc.setDepthStencilState(Some(rs.depth_state(stencil)));
        }
        enc.setViewport(MTLViewport { originX: 0.0, originY: 0.0, width: dw as f64, height: dh as f64, znear: 0.0, zfar: 1.0 });
        enc.setScissorRect(MTLScissorRect { x: dx as _, y: dy as _, width: w as _, height: h as _ });
        self.tset(gpu, 0);
        enc.setArgumentTable_atStages(&self.table, MTLRenderStages::Vertex | MTLRenderStages::Fragment);
        unsafe { enc.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3) };
        enc.endEncoding();
        Ok(())
    }

    fn encode_clear_dsv(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, sync: &mut Sync, c: &wire::m4dx_cmd_clear_dsv) {
        let Some(tex) = (unsafe { handles::texture(c.texture) }) else { return };
        if !sub_ok(&tex, c.mip, c.slice) {
            return;
        }
        let rp = MTL4RenderPassDescriptor::new();
        let has_stencil = tex.mtl.pixelFormat() == MTLPixelFormat::Depth32Float_Stencil8;
        let da = rp.depthAttachment();
        da.setTexture(Some(&tex.mtl));
        da.setLevel(c.mip as _);
        da.setSlice(c.slice as _);
        da.setLoadAction(if c.flags & 1 != 0 { MTLLoadAction::Clear } else { MTLLoadAction::Load });
        da.setStoreAction(MTLStoreAction::Store);
        da.setClearDepth(clear_depth_value(tex.mtl.pixelFormat(), c.depth));
        if has_stencil {
            let sa = rp.stencilAttachment();
            sa.setTexture(Some(&tex.mtl));
            sa.setLevel(c.mip as _);
            sa.setSlice(c.slice as _);
            sa.setLoadAction(if c.flags & 2 != 0 { MTLLoadAction::Clear } else { MTLLoadAction::Load });
            sa.setStoreAction(MTLStoreAction::Store);
            sa.setClearStencil(c.stencil);
        }
        crate::stats::enc_open(cb as *const _ as *const u8 as usize, "R");
        crate::timestamps::work();
        let Some(enc) = cb.renderCommandEncoderWithDescriptor(&rp) else { return };
        crate::faultlog::pass(cb, &rp, crate::faultlog::Kind::Clear);
        crate::passlog::ev(|| format!("K d {:x}:{}:{}:{} {}x{} f{}", c.texture, c.mip, c.slice, tex.mtl.pixelFormat().0, tex.width >> c.mip, tex.height >> c.mip, c.flags));
        sync.pass(ProtocolObject::from_ref(&*enc), &[c.texture]);
        sync.end(ProtocolObject::from_ref(&*enc), Sync::RENDER);
        enc.endEncoding();
    }

    /// M4DX_CLEAR_FOLD=b: the pending clears (full views, no rects) in as few render passes as possible.
    /// Clears of different subresources are independent (pending_clears keeps one per view), so their order
    /// doesn't matter. Each pass is synchronised as a clear pass of its own would be (Sync::pass with all its
    /// textures, then Sync::end).
    /// - A run of clears of consecutive slices (or depth planes of a 3D texture) of one texture, mip, format
    ///   and value (an array or 3D RTV's clear, expanded per slice by the PE side) is one layered pass: the
    ///   Clear load action clears every layer of [slice, slice + n) (renderTargetArrayLength, as begin_render
    ///   renders to such views; tests/clearfold checks both kinds).
    /// - Other clears of views with the same size and sample count share one pass, as up to 8 colour
    ///   attachments (64 bytes per pixel at most) and one depth/stencil attachment, one view per texture.
    /// Anything else is a pass of its own, as before.
    fn encode_clears_batched(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, sync: &mut Sync, mut rest: Vec<PendingClear>) {
        // Render size, sample count and colour bytes per pixel (0 for depth) of a clear's view, if valid.
        let extent = |p: &PendingClear| -> Option<(u32, u32, usize, u32)> {
            let tex = unsafe { handles::texture(p.texture()) }?;
            let (mip, ok, bpp) = match p {
                PendingClear::Rtv(c) => (c.mip, c.has_rect == 0 && rt_ok(&tex, c.mip, c.slice), crate::formats::bytes_per_element(tex.attachment(c.dxgi_format).pixelFormat())?),
                PendingClear::Dsv(c) => (c.mip, c.has_rect == 0 && sub_ok(&tex, c.mip, c.slice), 0),
            };
            ok.then(|| ((tex.width >> mip).max(1), (tex.height >> mip).max(1), tex.mtl.sampleCount(), bpp))
        };
        let same_value = |a: &wire::m4dx_cmd_clear_rtv, b: &wire::m4dx_cmd_clear_rtv| {
            a.texture == b.texture && a.mip == b.mip && a.dxgi_format == b.dxgi_format && a.rgba.map(f32::to_bits) == b.rgba.map(f32::to_bits)
        };
        while !rest.is_empty() {
            let first = rest.remove(0);
            // A layered run starting at this slice.
            if let PendingClear::Rtv(c) = &first {
                let layered = unsafe { handles::texture(c.texture) }.filter(|t| c.has_rect == 0 && rt_ok(t, c.mip, c.slice));
                if let Some(tex) = layered {
                    let mut n = 1u32;
                    while let Some(k) = rest.iter().position(|p| matches!(p, PendingClear::Rtv(o) if o.has_rect == 0 && same_value(o, c) && o.slice == c.slice + n && rt_ok(&tex, o.mip, o.slice))) {
                        rest.remove(k);
                        n += 1;
                    }
                    if n > 1 {
                        self.encode_clear_layered(cb, sync, &tex, c, n);
                        continue;
                    }
                }
            }
            let Some(key) = extent(&first) else {
                self.encode_pending_clear(cb, sync, &first);
                continue;
            };
            let mut group = vec![first];
            let (mut colours, mut depth, mut bytes) = (0, false, key.3);
            match &group[0] {
                PendingClear::Rtv(_) => colours = 1,
                PendingClear::Dsv(_) => depth = true,
            }
            let mut i = 0;
            while i < rest.len() && (colours < 8 || !depth) {
                let p = &rest[i];
                let tex = p.texture();
                let e = extent(p);
                let fits = e.is_some_and(|e| (e.0, e.1, e.2) == (key.0, key.1, key.2))
                    && !group.iter().any(|g| g.texture() == tex)
                    // Another view of the same texture pending: it may start a layered run of its own.
                    && !rest.iter().enumerate().any(|(j, o)| j != i && o.texture() == tex)
                    && match p {
                        PendingClear::Rtv(_) => colours < 8 && bytes + e.map_or(0, |e| e.3) <= 64,
                        PendingClear::Dsv(_) => !depth,
                    };
                if fits {
                    let p = rest.remove(i);
                    match &p {
                        PendingClear::Rtv(_) => {
                            colours += 1;
                            bytes += e.map_or(0, |e| e.3);
                        }
                        PendingClear::Dsv(_) => depth = true,
                    }
                    group.push(p);
                } else {
                    i += 1;
                }
            }
            if group.len() == 1 {
                self.encode_pending_clear(cb, sync, &group[0]);
            } else {
                self.encode_clear_group(cb, sync, &group, key.0, key.1);
            }
        }
    }

    fn encode_pending_clear(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, sync: &mut Sync, p: &PendingClear) {
        match p {
            PendingClear::Rtv(c) => self.encode_clear_rtv(cb, sync, c),
            PendingClear::Dsv(c) => self.encode_clear_dsv(cb, sync, c),
        }
    }

    /// M4DX_CLEAR_FOLD=b: slices [c.slice, c.slice + n) of one view cleared to one value, as one layered pass.
    fn encode_clear_layered(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, sync: &mut Sync, tex: &crate::device::Texture, c: &wire::m4dx_cmd_clear_rtv, n: u32) {
        let rp = MTL4RenderPassDescriptor::new();
        let att = unsafe { rp.colorAttachments().objectAtIndexedSubscript(0) };
        att.setTexture(Some(&tex.attachment(c.dxgi_format)));
        att.setLevel(c.mip as _);
        set_layer(&att, tex, c.slice);
        att.setLoadAction(MTLLoadAction::Clear);
        att.setStoreAction(MTLStoreAction::Store);
        let v = crate::formats::clear_color(att.texture().map_or(MTLPixelFormat::Invalid, |t| t.pixelFormat()), c.rgba);
        att.setClearColor(MTLClearColor { red: v[0], green: v[1], blue: v[2], alpha: v[3] });
        let (w, h) = ((tex.width >> c.mip).max(1), (tex.height >> c.mip).max(1));
        rp.setRenderTargetWidth(w as _);
        rp.setRenderTargetHeight(h as _);
        rp.setRenderTargetArrayLength(n as _);
        crate::stats::enc_open(cb as *const _ as *const u8 as usize, "R");
        crate::timestamps::work();
        let Some(enc) = cb.renderCommandEncoderWithDescriptor(&rp) else { return };
        crate::faultlog::pass(cb, &rp, crate::faultlog::Kind::Clear);
        crate::passlog::ev(|| format!("K l {:x}:{}:{}:{} {w}x{h} n{n}", c.texture, c.mip, c.slice, att.texture().map_or(0, |t| t.pixelFormat().0)));
        crate::stats::count(crate::stats::CLEARS_BATCHED, n as u64 - 1);
        sync.pass(ProtocolObject::from_ref(&*enc), &[c.texture]);
        sync.end(ProtocolObject::from_ref(&*enc), Sync::RENDER);
        enc.endEncoding();
    }

    /// M4DX_CLEAR_FOLD=b: clears of views of one size and sample count (at most 8 colour, one depth/stencil,
    /// valid: `extent` checked them) as the attachments of one pass.
    fn encode_clear_group(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, sync: &mut Sync, group: &[PendingClear], w: u32, h: u32) {
        let rp = MTL4RenderPassDescriptor::new();
        let mut slot = 0usize;
        let mut texs: Vec<u64> = Vec::with_capacity(group.len());
        for p in group {
            let Some(tex) = (unsafe { handles::texture(p.texture()) }) else { continue };
            texs.push(p.texture());
            match p {
                PendingClear::Rtv(c) => {
                    let att = unsafe { rp.colorAttachments().objectAtIndexedSubscript(slot) };
                    slot += 1;
                    att.setTexture(Some(&tex.attachment(c.dxgi_format)));
                    att.setLevel(c.mip as _);
                    set_layer(&att, &tex, c.slice);
                    att.setLoadAction(MTLLoadAction::Clear);
                    att.setStoreAction(MTLStoreAction::Store);
                    let v = crate::formats::clear_color(att.texture().map_or(MTLPixelFormat::Invalid, |t| t.pixelFormat()), c.rgba);
                    att.setClearColor(MTLClearColor { red: v[0], green: v[1], blue: v[2], alpha: v[3] });
                }
                PendingClear::Dsv(c) => {
                    let has_stencil = tex.mtl.pixelFormat() == MTLPixelFormat::Depth32Float_Stencil8;
                    let da = rp.depthAttachment();
                    da.setTexture(Some(&tex.mtl));
                    da.setLevel(c.mip as _);
                    da.setSlice(c.slice as _);
                    da.setLoadAction(if c.flags & 1 != 0 { MTLLoadAction::Clear } else { MTLLoadAction::Load });
                    da.setStoreAction(MTLStoreAction::Store);
                    da.setClearDepth(clear_depth_value(tex.mtl.pixelFormat(), c.depth));
                    if has_stencil {
                        let sa = rp.stencilAttachment();
                        sa.setTexture(Some(&tex.mtl));
                        sa.setLevel(c.mip as _);
                        sa.setSlice(c.slice as _);
                        sa.setLoadAction(if c.flags & 2 != 0 { MTLLoadAction::Clear } else { MTLLoadAction::Load });
                        sa.setStoreAction(MTLStoreAction::Store);
                        sa.setClearStencil(c.stencil);
                    }
                }
            }
        }
        rp.setRenderTargetWidth(w as _);
        rp.setRenderTargetHeight(h as _);
        crate::stats::enc_open(cb as *const _ as *const u8 as usize, "R");
        crate::timestamps::work();
        let Some(enc) = cb.renderCommandEncoderWithDescriptor(&rp) else { return };
        crate::faultlog::pass(cb, &rp, crate::faultlog::Kind::Clear);
        crate::passlog::ev(|| {
            let mut l = format!("K g {} {w}x{h}", group.len());
            for p in group {
                match p {
                    PendingClear::Rtv(c) => l += &format!(" c:{:x}:{}:{}", c.texture, c.mip, c.slice),
                    PendingClear::Dsv(c) => l += &format!(" d:{:x}:{}:{}:f{}", c.texture, c.mip, c.slice, c.flags),
                }
            }
            l
        });
        crate::stats::count(crate::stats::CLEARS_BATCHED, group.len() as u64 - 1);
        sync.pass(ProtocolObject::from_ref(&*enc), &texs);
        sync.end(ProtocolObject::from_ref(&*enc), Sync::RENDER);
        enc.endEncoding();
    }

    fn encode_dispatch(
        &self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp, up: &mut UploadRing, done: u64, retire: u64, c: &wire::m4dx_cmd_dispatch,
    ) -> Result<(), &'static str> {
        if crate::env_flags::trace() {
            eprintln!("m4dx: dispatch {}x{}x{} cs={:016x}", c.x, c.y, c.z, it.compute.as_ref().map_or(0, |p| p.hash));
        }
        let Some(p) = it.compute.clone() else { return Ok(()) };
        if c.x == 0 || c.y == 0 || c.z == 0 || p.skip {
            return Ok(());
        }
        // M4DX_PSO_DEFER: waits for the compile; a failed one drops the dispatch.
        let Some(state) = p.state.get() else { return Ok(()) };
        // Consecutive dispatches share one compute encoder (MTL4 runs them concurrently unless a
        // barrier says otherwise; D3D12 orders them only through barriers too). A queue barrier
        // inside the encoder also orders the dispatches before it in this encoder.
        let access = dispatch_overlap().then(|| dispatch_access(&p, &it.root[1]));
        let enc = match &it.cenc {
            Some(e) => {
                let e = e.clone();
                it.sync.app_continue(ProtocolObject::from_ref(&*e), access.as_ref());
                it.pl_cops += 1;
                crate::timestamps::work(); // no shared stamp across this (M4DX_TS_MERGE)
                e
            }
            None => {
                let e = new_cenc(cb, "dispatch").ok_or("no compute encoder")?;
                crate::passlog::ev(|| "C d".to_string());
                it.pl_cops = 1;
                it.sync.app(ProtocolObject::from_ref(&*e), access.as_ref());
                it.cenc = Some(e.clone());
                it.ctab_bound = false;
                it.cpso = None;
                e
            }
        };
        if !it.pstats.is_empty() {
            let t = p.tg_size;
            it.pstats_cpu[10] += c.x as u64 * c.y as u64 * c.z as u64 * (t.width * t.height * t.depth) as u64; // CSInvocations
        }
        crate::passlog::ev(|| format!("D {:x} {}", p.hash, c.x as u64 * c.y as u64 * c.z as u64));
        crate::faultlog::dispatch(cb, p.hash, c.x as u64 * c.y as u64 * c.z as u64);
        // M4DX_BIND_DIET: not again for the pipeline the encoder has (`cpso` holds it, so its address
        // can't come back as another pipeline's).
        let same = it.cpso.as_ref().is_some_and(|c| Arc::ptr_eq(c, &p));
        crate::calls::set(crate::calls::K::ComputePso, same);
        if !(same && bind_diet()) {
            enc.setComputePipelineState(state);
            it.cpso = Some(p.clone());
        }
        self.bind_root(it, 1, up, done, retire)?;
        self.bind_compute_table(it, &enc);
        crate::calls::n(crate::calls::K::Dispatch, 1);
        enc.dispatchThreadgroups_threadsPerThreadgroup(
            MTLSize { width: c.x as _, height: c.y as _, depth: c.z as _ },
            p.tg_size,
        );
        Ok(())
    }

    /// A draw with a GS/HS/DS pipeline: object/mesh threadgroups per gsemu, with the draw
    /// arguments and draw info in upload memory at kIRArgumentBufferDrawArgumentsBindPoint (4)
    /// and kIRArgumentBufferUniformsBindPoint (5), and for tessellation the tessellator tables
    /// at kIRRuntimeTessellatorTablesBindPoint (7).
    #[allow(clippy::too_many_arguments)]
    fn emulated_draw(&self, it: &Interp, up: &mut UploadRing, done: u64, retire: u64, emu: crate::pipeline::Emu, indexed: Option<(bool, u64, u32, i32)>, count: u32, instances: u32, start_vertex: u32, start_instance: u32) {
        use crate::gsemu;
        let Some(prim) = gsemu::Prim::from_d3d(it.topology) else { return };
        let d = match emu {
            crate::pipeline::Emu::Geometry(cfg) => gsemu::geometry(&cfg, prim, indexed, count, instances, start_vertex, start_instance),
            crate::pipeline::Emu::Tessellation(mut cfg) => {
                // The IA's patch list sets the control points per patch, even when the HS declares
                // a different input count (vkd3d test_quad_tessellation_wrong_input_count).
                if let 33..=64 = it.topology {
                    cfg.hs_input_control_point_count = it.topology - 32;
                }
                gsemu::tessellation(&cfg, prim, indexed, count, instances, start_vertex, start_instance)
            }
        };
        if d.object_tg_count.0 == 0 || d.object_tg_count.1 == 0 {
            return;
        }
        let Some((cpu, gpu)) = up.alloc(&self.device, gsemu::SCRATCH_SIZE, done, retire) else { return };
        gsemu::write_scratch(&d, cpu);
        let enc = it.enc.as_ref().unwrap();
        self.tset(gpu, 4);
        self.tset(gpu + gsemu::SCRATCH_INFO_OFFSET, 5);
        if let crate::pipeline::Emu::Tessellation(_) = emu {
            match self.device.tessellator_tables() {
                Some(va) => self.tset(va, 7), // kIRRuntimeTessellatorTablesBindPoint
                None => return,
            }
        }
        enc.setArgumentTable_atStages(&self.table, MTLRenderStages::Object | MTLRenderStages::Mesh | MTLRenderStages::Fragment);
        if let Some(mem) = d.object_tg_memory {
            unsafe { enc.setObjectThreadgroupMemoryLength_atIndex(mem as _, 0) };
        }
        if crate::env_flags::trace() {
            eprintln!("m4dx: emulated draw {prim:?} count {count} x{instances}: {d:?}");
        }
        enc.drawMeshThreadgroups_threadsPerObjectThreadgroup_threadsPerMeshThreadgroup(
            MTLSize { width: d.object_tg_count.0 as _, height: d.object_tg_count.1 as _, depth: 1 },
            MTLSize { width: d.object_tg_size as _, height: 1, depth: 1 },
            MTLSize { width: d.mesh_tg_size as _, height: 1, depth: 1 },
        );
    }

    /// A strip draw whose PSO cut value isn't Metal's (see strip_cut_rewrite): copies the draw's
    /// indices into a 32-bit index buffer where only the D3D12 cut value is all-ones, with a kernel
    /// between render passes. Returns the replacement index buffer (indices from 0).
    #[allow(clippy::too_many_arguments)]
    fn rewrite_strip_indices(
        &self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp, up: &mut UploadRing, done: u64, retire: u64,
        ib: &wire::m4dx_cmd_set_index_buffer, start_index: u32, count: u32, mode: u32,
    ) -> Result<Option<wire::m4dx_cmd_set_index_buffer>, &'static str> {
        // A compute pass: the previous list's open render pass ends first.
        it.end_carry();
        let Ok(k) = self.device.clear.get_or_init(|| crate::clear::Kernels::new(&self.device)) else { return Ok(None) };
        let p = k.pipeline(&self.device, "index_cut").ok_or("index_cut kernel")?;
        let isz = if mode & 1 != 0 { 4u64 } else { 2u64 };
        let start = start_index as u64 * isz;
        let avail = ((ib.size as u64).saturating_sub(start) / isz).min(count as u64) as u32;
        let n = count as u64 * 4;
        let (_, dst) = up.alloc(&self.device, n, done, retire).ok_or("upload ring")?;
        let mut args = Vec::with_capacity(40);
        args.extend_from_slice(&(ib.gpu_va + start).to_le_bytes());
        args.extend_from_slice(&(ib.gpu_va + start).to_le_bytes());
        args.extend_from_slice(&dst.to_le_bytes());
        for v in [count, avail, mode, 0] {
            args.extend_from_slice(&v.to_le_bytes());
        }
        let (cpu, gpu) = up.alloc(&self.device, args.len() as u64, done, retire).ok_or("upload ring")?;
        unsafe { std::ptr::copy_nonoverlapping(args.as_ptr(), cpu, args.len()) };
        it.op = crate::stats::PASS_END_ATTACHMENTS;
        it.end_render();
        let enc = self.transfer_encoder(cb, it)?;
        enc.setComputePipelineState(&p);
        self.tset(gpu, 0);
        enc.setArgumentTable(Some(&self.table));
        enc.dispatchThreads_threadsPerThreadgroup(MTLSize { width: count as _, height: 1, depth: 1 }, MTLSize { width: 64, height: 1, depth: 1 });
        Ok(Some(wire::m4dx_cmd_set_index_buffer { gpu_va: dst, size: n as _, format: 42, ..*ib }))
    }

    /// Begin/EndQuery of a pipeline-statistics query (no encoder is open). BeginQuery zeroes the
    /// slot and makes slot + 56 (PSInvocations) an occlusion address, so the samples render passes
    /// count while it is active land there: Metal has no fragment-invocation counter, and passed
    /// samples are the closest it has (no helper lanes, counts discarded and late-Z-failed pixels
    /// out). EndQuery adds the counts known at encode time since BeginQuery.
    #[allow(clippy::too_many_arguments)]
    fn pstats_query(
        &self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp, up: &mut UploadRing, done: u64, retire: u64, c: &wire::m4dx_cmd_write_query,
        dst: &crate::device::Buffer,
    ) -> Result<(), &'static str> {
        let slot = dst.gpu_va + c.offset;
        let words = (c.size / 8).clamp(11, 14);
        let ps = slot + 56;
        self.close_occlusion_segment(cb, it, up, done, retire)?;
        let begun = it.pstats.iter().position(|q| q.0 == slot).map(|i| it.pstats.remove(i).2);
        it.occlusion.retain(|&q| q != ps);
        if c.kind == wire::M4DX_QUERY_PSTATS_BEGIN {
            let n = words as usize * 8;
            let (cpu, _) = up.alloc(&self.device, n as u64, done, retire).ok_or("upload ring")?;
            let (chunk, off) = up.last();
            unsafe { std::ptr::write_bytes(cpu, 0, n) };
            let enc = new_cenc(cb, "query_pstats").ok_or("no compute encoder")?;
            it.sync.internal(ProtocolObject::from_ref(&*enc));
            unsafe { enc.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(&chunk, off as _, &dst.mtl, c.offset as _, n as _) };
            enc.endEncoding();
            it.occlusion_seen = true;
            it.occlusion.push(ps);
            it.pstats.push((slot, words, it.pstats_cpu));
        }
        if c.kind == wire::M4DX_QUERY_PSTATS_END {
            if let Some(begin) = begun {
                let mut delta = [0u8; 14 * 8];
                for i in 0..14 {
                    delta[i * 8..i * 8 + 8].copy_from_slice(&it.pstats_cpu[i].wrapping_sub(begin[i]).to_le_bytes());
                }
                let k = self.device.clear.get_or_init(|| crate::clear::Kernels::new(&self.device));
                let Ok(k) = k else { return Err("query kernels") };
                let p = k.pipeline(&self.device, "pstats_add").ok_or("pstats kernel")?;
                let (dcpu, dgpu) = up.alloc(&self.device, delta.len() as u64, done, retire).ok_or("upload ring")?;
                unsafe { std::ptr::copy_nonoverlapping(delta.as_ptr(), dcpu, delta.len()) };
                let mut args = [0u8; 24];
                args[..8].copy_from_slice(&dgpu.to_le_bytes());
                args[8..16].copy_from_slice(&slot.to_le_bytes());
                args[16..20].copy_from_slice(&words.to_le_bytes());
                let (acpu, agpu) = up.alloc(&self.device, 24, done, retire).ok_or("upload ring")?;
                unsafe { std::ptr::copy_nonoverlapping(args.as_ptr(), acpu, 24) };
                let enc = new_cenc(cb, "query_pstats").ok_or("no compute encoder")?;
                it.sync.internal(ProtocolObject::from_ref(&*enc));
                enc.setComputePipelineState(&p);
                self.tset(agpu, 0);
                enc.setArgumentTable(Some(&self.table));
                enc.dispatchThreads_threadsPerThreadgroup(MTLSize { width: 1, height: 1, depth: 1 }, MTLSize { width: 1, height: 1, depth: 1 });
                enc.endEncoding();
            }
        }
        self.open_occlusion_segment(it, up, done, retire)
    }

    /// ExecuteIndirect while pipeline-statistics queries are active: sums the records' counts into
    /// each active query on the GPU (clear.rs pstats_indirect), before the commands run.
    #[allow(clippy::too_many_arguments)]
    fn pstats_indirect(
        &self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp, up: &mut UploadRing, done: u64, retire: u64, rec: u64, count: u64, stride_words: u32,
        n: u32, mode: u32, flags: u32, tg: u32,
    ) -> Result<(), &'static str> {
        let k = self.device.clear.get_or_init(|| crate::clear::Kernels::new(&self.device));
        let Ok(k) = k else { return Err("query kernels") };
        let p = k.pipeline(&self.device, "pstats_indirect").ok_or("pstats kernel")?;
        it.end_encoder();
        let enc = new_cenc(cb, "query_pstats_indirect").ok_or("no compute encoder")?;
        it.sync.internal(ProtocolObject::from_ref(&*enc));
        enc.setComputePipelineState(&p);
        for &(slot, _, _) in &it.pstats {
            let mut a = Vec::with_capacity(48);
            for v in [rec, slot, count] {
                a.extend_from_slice(&v.to_le_bytes());
            }
            for v in [stride_words, n, mode, it.topology, flags, tg] {
                a.extend_from_slice(&v.to_le_bytes());
            }
            let (cpu, gpu) = up.alloc(&self.device, a.len() as u64, done, retire).ok_or("upload ring")?;
            unsafe { std::ptr::copy_nonoverlapping(a.as_ptr(), cpu, a.len()) };
            self.tset(gpu, 0);
            enc.setArgumentTable(Some(&self.table));
            enc.dispatchThreads_threadsPerThreadgroup(MTLSize { width: 1, height: 1, depth: 1 }, MTLSize { width: 1, height: 1, depth: 1 });
        }
        enc.endEncoding();
        Ok(())
    }

    /// Ends the current occlusion segment: adds its sample count to every active query.
    fn close_occlusion_segment(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp, up: &mut UploadRing, done: u64, retire: u64) -> Result<(), &'static str> {
        let Some((_, _, seg)) = it.visibility.take() else { return Ok(()) };
        if it.occlusion.is_empty() {
            return Ok(());
        }
        let k = self.device.clear.get_or_init(|| crate::clear::Kernels::new(&self.device));
        let Ok(k) = k else { return Err("query kernels") };
        let p = k.pipeline(&self.device, "query_add").ok_or("query kernel")?;
        let enc = new_cenc(cb, "query_add").ok_or("no compute encoder")?;
        it.sync.internal(ProtocolObject::from_ref(&*enc));
        enc.setComputePipelineState(&p);
        for &q in &it.occlusion {
            let mut args = [0u8; 16];
            args[..8].copy_from_slice(&seg.to_le_bytes());
            args[8..].copy_from_slice(&q.to_le_bytes());
            let (cpu, gpu) = up.alloc(&self.device, 16, done, retire).ok_or("upload ring")?;
            unsafe { std::ptr::copy_nonoverlapping(args.as_ptr(), cpu, 16) };
            self.tset(gpu, 0);
            enc.setArgumentTable(Some(&self.table));
            enc.dispatchThreads_threadsPerThreadgroup(MTLSize { width: 1, height: 1, depth: 1 }, MTLSize { width: 1, height: 1, depth: 1 });
        }
        enc.endEncoding();
        Ok(())
    }

    /// Starts a new occlusion segment (a zeroed counter in upload memory) if any query is active.
    fn open_occlusion_segment(&self, it: &mut Interp, up: &mut UploadRing, done: u64, retire: u64) -> Result<(), &'static str> {
        if it.occlusion.is_empty() {
            it.visibility = None;
            return Ok(());
        }
        if it.vis_free() == 0 {
            self.new_vis_region(it, up, done, retire)?;
        }
        it.visibility = it.vis_slot();
        Ok(())
    }

    /// A fresh region of zeroed segment slots.
    fn new_vis_region(&self, it: &mut Interp, up: &mut UploadRing, done: u64, retire: u64) -> Result<(), &'static str> {
        // Metal ignores visibility-result offsets past 256 KB ("maximum visibility query offset", Metal
        // feature set tables): counts there are never written and the queries read 0. Satisfactory, 2026-12-16:
        // regions deep in 1 MB upload chunks made most queries "occluded", and objects popped in and out.
        let (cpu, gpu) = up.alloc_below(&self.device, vis_slots() * 8, VIS_MAX_OFFSET, done, retire).ok_or("upload ring")?;
        unsafe { std::ptr::write_bytes(cpu, 0, (vis_slots() * 8) as usize) };
        let (chunk, off) = up.last();
        it.vis_region = Some((chunk, off, gpu, 0));
        Ok(())
    }

    /// Before a render pass of a list that uses occlusion queries: make sure the region has room
    /// for Begin/EndQuery inside the pass. A segment still open in a full region is closed and
    /// continued in a new one (no encoder is open here).
    fn prepare_pass_visibility(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp, up: &mut UploadRing, done: u64, retire: u64) -> Result<(), &'static str> {
        if !it.occlusion_seen || it.vis_free() >= 8 {
            return Ok(());
        }
        if it.visibility.is_some() {
            self.close_occlusion_segment(cb, it, up, done, retire)?;
            self.new_vis_region(it, up, done, retire)?;
            self.open_occlusion_segment(it, up, done, retire)
        } else {
            self.new_vis_region(it, up, done, retire)
        }
    }

    /// Begin/EndQuery of an occlusion query inside an open render pass whose visibility buffer is
    /// the region: switch the counting offset and defer the slot arithmetic. False if it can't
    /// (no region attached, region or op list full): the caller ends the pass instead.
    fn occlusion_in_pass(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp, up: &mut UploadRing, done: u64, retire: u64, c: &wire::m4dx_cmd_write_query, slot: u64) -> bool {
        if it.enc.is_none() || !it.pass_vis || it.vis_free() == 0 {
            return false;
        }
        let active_after = match c.kind {
            wire::M4DX_QUERY_OCCLUSION_BEGIN => it.occlusion.len() + !it.occlusion.contains(&slot) as usize,
            _ => it.occlusion.iter().filter(|&&q| q != slot).count(),
        };
        // What this call adds at most: a record (serial: a step) per active query, and one for this query.
        let need = it.occlusion.len() as u32 + 1;
        if it.qops.as_ref().map_or(0, |q| q.len()) + need > qops_cap() {
            return false;
        }
        if it.qops.is_none() {
            let k = self.device.clear.get_or_init(|| crate::clear::Kernels::new(&self.device));
            let Ok(k) = k else { return false };
            let Some(pso) = k.pipeline(&self.device, if qops_serial() { "query_ops" } else { "query_sum" }) else {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| eprintln!("m4dx: no kernel for occlusion queries inside a pass: every Begin/EndQuery ends its render pass (slow)"));
                return false;
            };
            let bytes = 16 + 24 * qops_cap() as u64;
            let Some((cpu, gpu)) = up.alloc(&self.device, bytes, done, retire) else { return false };
            unsafe {
                std::ptr::copy_nonoverlapping((gpu + 16).to_le_bytes().as_ptr(), cpu, 8);
                std::ptr::write_bytes(cpu.add(8), 0, 8);
            }
            let recs = (!qops_serial()).then(Default::default);
            it.qops = Some(QueryOps { cb: cb.retain(), pso, table: self.table.0.clone(), cpu, gpu, n: 0, recs });
        }
        let q = it.qops.as_mut().unwrap();
        if let Some((_, _, seg)) = it.visibility.take() {
            for &a in &it.occlusion {
                q.add(a, seg);
            }
        }
        match c.kind {
            wire::M4DX_QUERY_OCCLUSION_BEGIN => {
                q.begin(slot, (c.size.clamp(8, 256) & !7) as u32);
                if !it.occlusion.contains(&slot) {
                    it.occlusion.push(slot);
                }
            }
            _ => {
                it.occlusion.retain(|&a| a != slot);
                if c.kind == wire::M4DX_QUERY_BINARY_END {
                    q.boolean(slot);
                }
            }
        }
        if active_after > 0 {
            it.visibility = it.vis_slot();
            let off = it.visibility.as_ref().unwrap().1;
            unsafe { it.enc.as_ref().unwrap().setVisibilityResultMode_offset(MTLVisibilityResultMode::Counting, off as _) };
        } else {
            unsafe { it.enc.as_ref().unwrap().setVisibilityResultMode_offset(MTLVisibilityResultMode::Disabled, 0) };
        }
        true
    }

    /// Stream-output pipelines: the top-level argument buffer in the derived root signature's
    /// layout (application parameters, then so.rs's root UAVs, then the static-sampler slot).
    fn so_bind(&self, it: &mut Interp, p: &Pipeline, up: &mut UploadRing, done: u64, retire: u64) -> Result<(), &'static str> {
        let (Some((_, app_n)), Some(rs)) = (&p.so, &p.rootsig) else { return Ok(()) };
        let app = &it.root[0].data;
        let mut data = vec![0u8; rs.tlab_size as usize];
        let app_end = (rs.offsets.get(*app_n).copied().unwrap_or(rs.tlab_size) as usize).min(app.len());
        data[..app_end].copy_from_slice(&app[..app_end]);
        // Info: see so::INFO_SIZE. Word 4 (zero) also stands in for unbound filled sizes.
        let (icpu, igpu) = up.alloc(&self.device, crate::so::INFO_SIZE, done, retire).ok_or("upload ring")?;
        unsafe { std::ptr::write_bytes(icpu, 0, crate::so::INFO_SIZE as usize) };
        it.so_info = icpu as usize;
        it.so_info_gpu = igpu;
        let mut addrs = [0u64; crate::so::EXTRA_UAVS as usize];
        for k in 0..4 {
            let v = &it.so[k];
            if v.buffer_va != 0 {
                addrs[k] = v.buffer_va;
                unsafe { std::ptr::write_unaligned((icpu as *mut u32).add(k), v.size.min(u32::MAX as u64) as u32) };
            }
            addrs[4 + k] = if v.filled_size_va != 0 && v.buffer_va != 0 { v.filled_size_va } else { igpu + 16 };
        }
        addrs[8] = igpu;
        // The index buffer, for strip cuts (emu_draw); 4-byte aligned, the rest in the start index.
        addrs[9] = if it.ib.gpu_va != 0 { it.ib.gpu_va & !3 } else { igpu };
        // An instrumented application GS stages its vertices (sogs.rs); so_gather sorts them out.
        it.so_staging = 0;
        if let Some(g) = p.so.as_ref().and_then(|(s, _)| s.app_gs.as_ref()) {
            let mut max_vertices = 0u64;
            for k in 0..4 {
                let v = &it.so[k];
                if v.buffer_va != 0 && v.filled_size_va != 0 && p.so.as_ref().unwrap().0.strides[k] != 0 {
                    max_vertices = max_vertices.max(v.size / p.so.as_ref().unwrap().0.strides[k] as u64);
                }
            }
            // Split draws (emu_draw) stage one instance at a time.
            let (count, instances) = it.so_draw;
            let instances = if p.so.as_ref().unwrap().0.split_instances { 1 } else { instances.max(1) };
            let draw_max = (!matches!(p.emu, Some(crate::pipeline::Emu::Tessellation(_))))
                .then(|| crate::so::gs_input_prims(it.topology, count) as u64 * instances as u64 * g.max_records as u64);
            let cap = crate::sogs::capacity(max_vertices, draw_max);
            let (scpu, sgpu) = up.alloc_any(&self.device, crate::sogs::staging_bytes(cap, g.record_bytes), done, retire).ok_or("SO staging")?;
            unsafe { std::ptr::copy_nonoverlapping([0u32, 0, cap, 0].as_ptr() as *const u8, scpu, 16) };
            addrs[10] = sgpu;
            it.so_staging = sgpu;
        } else {
            addrs[10] = igpu;
        }
        for (k, a) in addrs.iter().enumerate() {
            if let Some(&off) = rs.offsets.get(app_n + k) {
                data[off as usize..off as usize + 8].copy_from_slice(&a.to_le_bytes());
            }
        }
        if let Some((slot, va)) = rs.static_table {
            data[slot as usize..slot as usize + 8].copy_from_slice(&va.to_le_bytes());
        }
        let (cpu, gpu) = up.alloc(&self.device, data.len() as u64, done, retire).ok_or("upload ring")?;
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), cpu, data.len());
        }
        self.tset(gpu, 2);
        self.tset(gpu, 3);
        Ok(())
    }

    /// M4DX_RT_COMPRESS (crate::rtc): a draw whose pixel shader's bindings include a view of one of the RT+UAV
    /// candidates it renders to, overlapping the bound subresource, marks that texture as a feedback target
    /// (never compressed from the next session). Bindings that can't be resolved (heap indexing, unbounded
    /// ranges, per-command root arguments) count as reading every attachment.
    fn rtc_feedback(it: &Interp, p: &Pipeline) {
        let Some(rts) = it.rts.as_ref() else { return };
        let mut keys: Option<Vec<u64>> = None;
        for i in 0..rts.count.min(8) as usize {
            let h = rts.rt[i].texture;
            if h == 0 {
                continue;
            }
            let Some(t) = (unsafe { handles::texture(h) }) else { continue };
            let Some(r) = t.rtc.as_deref() else { continue };
            // M4DX_RT_COMPRESS_SELF: `self_reads` has checked the compressed ones.
            if r.compressed && crate::rtc::self_on() || !r.feedback_check() {
                continue;
            }
            let k = keys.get_or_insert_with(|| {
                let mut k = Vec::new();
                if it.rr_any_args {
                    k.push(crate::uavres::ANY);
                } else {
                    let root = &it.root[0];
                    let (hash, data) = root.sig.as_ref().map_or((0, &[][..]), |s| (s.ir.1, &root.data[..]));
                    crate::uavres::resolve_ids(&p.rtc_ps, hash, data, &mut k);
                }
                k
            });
            let v = &rts.rt[i];
            let (any, hit) = crate::rtc::feedback(k, h, v.mip, v.slice, v.slices);
            if any || hit {
                r.note_feedback(any);
            }
        }
    }

    /// M4DX_RT_COMPRESS_SELF (crate::rtc): the colour slots whose compressed texture some shader stage of this draw may
    /// read at the mip and slices it renders to. Bindings that can't be resolved count as reading every attachment.
    fn self_reads(it: &mut Interp, p: &Arc<Pipeline>) -> u8 {
        let Some(rts) = it.rts.as_ref() else { return 0 };
        // Views may have been made or destroyed since a pass that goes on over several calls began.
        let views = crate::rtc::views_gen();
        let c = &mut it.self_targets;
        if c.views != Some(views) {
            c.views = Some(views);
            c.slots = 0;
            c.ids.clear();
            for (i, v) in rts.rt.iter().enumerate().take(rts.count.min(8) as usize) {
                if v.texture != 0 && unsafe { handles::texture(v.texture) }.is_some_and(|t| t.rtc.as_deref().is_some_and(|r| r.twin_if_created().is_some())) {
                    c.slots |= 1 << i;
                    crate::rtc::ids_of(v.texture, v.mip, v.slice, v.slices, |id| c.ids.push((id, 1 << i)));
                }
            }
        }
        let uses = [&p.rtc_ps, &p.rr_geo];
        if c.slots == 0 || !uses.iter().any(|u| u.access) {
            return 0;
        }
        let slots = (0..8).fold(0u8, |m, i| if p.rt_formats[i] != 0 { m | 1 << i } else { m }) & c.slots;
        if slots == 0 {
            return 0;
        }
        c.read.clear();
        if it.rr_any_args {
            c.read.push(crate::uavres::ANY);
        } else {
            let root = &it.root[0];
            let (hash, data) = root.sig.as_ref().map_or((0, &[][..]), |s| (s.ir.1, &root.data[..]));
            for u in uses {
                crate::uavres::resolve_ids(u, hash, data, &mut c.read);
            }
        }
        let any = c.read.contains(&crate::uavres::ANY);
        let hits = if any { slots } else { c.ids.iter().filter(|(id, _)| c.read.contains(id)).fold(0, |m, (_, s)| m | s) & slots };
        for i in (0..8).filter(|i| hits & 1 << i != 0) {
            if let Some(t) = unsafe { handles::texture(rts.rt[i].texture) } {
                t.rtc.as_deref().unwrap().note_feedback(any);
            }
        }
        hits
    }

    /// M4DX_RT_COMPRESS_SELF: the next pass draws into the twins of the targets in `slots`, which take their contents
    /// here; `Interp::end_render` copies them back. No pass is open.
    fn redirect(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp, slots: u8) {
        // What is still to be cleared is cleared in the target itself: the draw may read it.
        self.flush_clears(cb, it);
        it.end_compute();
        let Some(rts) = it.rts else { return };
        let mut parts = Vec::new();
        for i in (0..8).filter(|i| slots & 1 << i != 0) {
            let v = &rts.rt[i];
            let Some(t) = (unsafe { handles::texture(v.texture) }) else { continue };
            let slices = v.slices.clamp(1, t.array.max(1).saturating_sub(v.slice).max(1));
            parts.push(Redirect { slot: i as u8, tex: t.clone(), mip: v.mip, slice: v.slice, slices });
        }
        if !parts.is_empty() && twin_copies(cb, &mut it.sync, &parts, false) {
            crate::stats::count(crate::stats::RTC_SELF_PASSES, 1);
            #[cfg(test)]
            rtc_tests::TWIN_PASSES.fetch_add(1, Relaxed);
            it.redirected = Some((unsafe { Retained::retain(cb as *const _ as *mut ProtocolObject<dyn MTL4CommandBuffer>) }.unwrap(), parts));
        }
    }

    /// M4DX_RT_COMPRESS (crate::rtc): a transition of a compressed RT+UAV texture into UNORDERED_ACCESS
    /// copies the subresource into its ShaderWrite twin, one out of it copies it back. The copy is M4DX's
    /// own work (Sync::internal): it waits for everything before it (the work the barrier orders) and
    /// everything after it waits for it. The BEGIN_ONLY half of a split barrier copies nothing (the
    /// resource is unused until the END_ONLY half). Every UAV use is also recorded in the profile.
    fn rtc_barrier(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp, c: &wire::m4dx_cmd_barrier, rec: &[u8]) -> Result<(), &'static str> {
        let enter = c.state_after & 0x8 != 0 && c.state_before & 0x8 == 0;
        let leave = c.state_before & 0x8 != 0 && c.state_after & 0x8 == 0;
        if !(enter || leave) {
            return Ok(());
        }
        let Some(t) = (unsafe { handles::texture(c.texture) }) else { return Ok(()) };
        let Some(r) = t.rtc.as_deref() else { return Ok(()) };
        r.note_uav();
        if !r.compressed {
            return Ok(());
        }
        let (sub, flags) = if rec.len() >= size_of::<wire::m4dx_cmd_barrier_ext>() {
            let x = read::<wire::m4dx_cmd_barrier_ext>(rec)?;
            (x.subresource, x.flags)
        } else {
            (u32::MAX, 0)
        };
        if flags & 1 != 0 {
            return Ok(());
        }
        let Some(twin) = r.twin(&self.device) else { return Ok(()) };
        let layers = if t.ty == MTLTextureType::Type3D { 1 } else { t.array };
        let Some(range) = crate::rtc::Rtc::subresource(sub, t.mips, layers) else { return Ok(()) };
        let (src, dst): (&ProtocolObject<dyn MTLTexture>, &ProtocolObject<dyn MTLTexture>) = if enter { (&t.mtl, twin) } else { (twin, &t.mtl) };
        it.end_carry();
        it.end_render();
        let enc = self.transfer_encoder(cb, it)?;
        crate::passlog::ev(|| format!("rtc {:x} {} {sub:x}", c.texture, if enter { "in" } else { "out" }));
        unsafe {
            match range {
                None => enc.copyFromTexture_toTexture(src, dst),
                Some((mip, layer)) => enc.copyFromTexture_sourceSlice_sourceLevel_toTexture_destinationSlice_destinationLevel_sliceCount_levelCount(
                    src, layer as _, mip as _, dst, layer as _, mip as _, 1, 1,
                ),
            }
        }
        crate::stats::count(crate::stats::RTC_COPIES, 1);
        Ok(())
    }

    /// A compute encoder for a copy (or a copy's fix-up kernel): the open one of consecutive
    /// dispatches/copies, or a new one. Copies stay fully ordered (Sync::transfer); between work in
    /// one encoder that takes an encoder barrier as well, not a new encoder.
    fn transfer_encoder(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp) -> Result<Retained<ProtocolObject<dyn MTL4ComputeCommandEncoder>>, &'static str> {
        self.copy_encoder(cb, it, CopyAccess::default())
    }

    /// `transfer_encoder` for a blit copy reading resource `src` and writing `dst` (handles as in the
    /// D3D12 barriers): with M4DX_COPY_NARROW and both in copy states by recorded barriers, it takes
    /// Sync::copy instead of a full barrier on both sides. `acc`: what the copy reads and writes (the handles,
    /// plus ranges for M4DX_BARRIER_RELAX=c).
    fn copy_encoder(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp, acc: CopyAccess) -> Result<Retained<ProtocolObject<dyn MTL4ComputeCommandEncoder>>, &'static str> {
        let (src, dst) = (acc.src.0, acc.dst.0);
        if it.sync.copy_known(src, dst) {
            if let Some(e) = &it.cenc {
                let e = e.clone();
                crate::passlog::ev(|| format!("T {} n", crate::stats::pass_end_name(it.op)));
                it.sync.copy(ProtocolObject::from_ref(&*e), true, &acc);
                it.pl_cops += 1;
                crate::timestamps::work(); // no shared stamp across this (M4DX_TS_MERGE)
                it.cpso = None;
                return Ok(e);
            }
            let e = new_cenc(cb, "copy_n").ok_or("no compute encoder")?;
            crate::passlog::ev(|| format!("C t {} n", crate::stats::pass_end_name(it.op)));
            it.pl_cops = 1;
            it.sync.copy(ProtocolObject::from_ref(&*e), false, &acc);
            it.cenc = Some(e.clone());
            it.ctab_bound = false;
            it.cpso = None;
            return Ok(e);
        }
        if let Some(e) = &it.cenc {
            let e = e.clone();
            crate::passlog::ev(|| format!("T {}", crate::stats::pass_end_name(it.op)));
            it.sync.transfer_continue(ProtocolObject::from_ref(&*e), &acc);
            it.pl_cops += 1;
            crate::timestamps::work(); // no shared stamp across this (M4DX_TS_MERGE)
            it.cpso = None;
            return Ok(e);
        }
        let e = new_cenc(cb, "copy").ok_or("no compute encoder")?;
        crate::passlog::ev(|| format!("C t {}", crate::stats::pass_end_name(it.op)));
        it.pl_cops = 1;
        it.sync.transfer(ProtocolObject::from_ref(&*e));
        it.sync.copy_start(ProtocolObject::from_ref(&*e), &acc);
        it.cenc = Some(e.clone());
        it.ctab_bound = false;
        it.cpso = None;
        Ok(e)
    }

    /// An emulated draw (prepare_draw done), plus stream output's bookkeeping.
    #[allow(clippy::too_many_arguments)]
    fn emu_draw(
        &self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp, up: &mut UploadRing, done: u64, retire: u64, emu: crate::pipeline::Emu,
        indexed: Option<(bool, u64, u32, i32)>, count: u32, instances: u32, start_vertex: u32, start_instance: u32,
    ) -> Result<(), &'static str> {
        // Instanced SO draws, one instance at a time (so.rs SoState::split_instances): SV_PrimitiveID
        // restarts per instance and the GS can't see the instance, so this is how primitives land
        // in instance order. The VS adds the info buffer's instance word to SV_InstanceID.
        if instances > 1 && it.so_info != 0 && it.pipeline.as_ref().is_some_and(|p| p.so.as_ref().is_some_and(|(s, _)| s.split_instances)) {
            for i in 0..instances {
                if i > 0 && !self.prepare_draw(cb, it, up, done, retire) {
                    return Ok(());
                }
                unsafe { std::ptr::write_unaligned((it.so_info as *mut u32).add(crate::so::INFO_INSTANCE_WORD as usize), i) };
                self.emu_draw_one(cb, it, up, done, retire, emu, indexed, count, 1, start_vertex, start_instance + i)?;
            }
            return Ok(());
        }
        self.emu_draw_one(cb, it, up, done, retire, emu, indexed, count, instances, start_vertex, start_instance)
    }

    /// One emulated draw and its SO update. SV_PrimitiveID restarts per instance and the GS can't
    /// see the instance, so instanced SO draws that aren't split set the info buffer's counted-slot
    /// flag: the GS then takes primitive slots from an atomic counter (order unspecified).
    #[allow(clippy::too_many_arguments)]
    fn emu_draw_one(
        &self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp, up: &mut UploadRing, done: u64, retire: u64, emu: crate::pipeline::Emu,
        indexed: Option<(bool, u64, u32, i32)>, count: u32, instances: u32, start_vertex: u32, start_instance: u32,
    ) -> Result<(), &'static str> {
        if it.so_info != 0 && it.pipeline.as_ref().is_some_and(|p| p.so.is_some()) {
            let info = it.so_info as *mut u32;
            // Counted slots when SV_PrimitiveID doesn't number the GS's primitives: instanced draws
            // (it restarts per instance) and tessellation (it numbers patches, not triangles).
            let mut flags = if instances > 1 || matches!(emu, crate::pipeline::Emu::Tessellation(_)) { crate::so::INFO_ATOMIC_SLOTS } else { 0 };
            // Strips with an index buffer: the GS drops primitives containing the cut index (Metal
            // always cuts at the all-ones index, so the native path does too).
            if let (Some((is32, va, start, _)), 3 | 5) = (indexed, it.topology) {
                flags |= crate::so::INFO_ATOMIC_SLOTS | crate::so::INFO_STRIP_CUT | if is32 { crate::so::INFO_INDEX_32 } else { 0 };
                let start = start + if is32 { 0 } else { ((va & 3) >> 1) as u32 };
                unsafe { std::ptr::write_unaligned(info.add(8), start) };
            }
            unsafe { std::ptr::write_unaligned(info.add(5), flags) };
        }
        it.pstats_draw(count, instances);
        self.emulated_draw(it, up, done, retire, emu, indexed, count, instances, start_vertex, start_instance);
        self.so_after_draw(cb, it, up, done, retire, count, instances)
    }

    /// After an SO draw: advance each bound BufferFilledSize by the whole primitives written.
    #[allow(clippy::too_many_arguments)]
    fn so_after_draw(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp, up: &mut UploadRing, done: u64, retire: u64, count: u32, instances: u32) -> Result<(), &'static str> {
        let Some(p) = it.pipeline.clone() else { return Ok(()) };
        let Some((so, _)) = &p.so else { return Ok(()) };
        let k = match self.device.so_kernels.get_or_init(|| crate::so::Kernels::new(&self.device)) {
            Ok(k) => k,
            Err(e) => {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| eprintln!("m4dx: {e}"));
                return Ok(());
            }
        };
        let mut mask = 0u32;
        let (mut filled, mut size) = ([0u64; 4], [0u32; 4]);
        for i in 0..4 {
            let v = &it.so[i];
            if v.buffer_va != 0 && v.filled_size_va != 0 && so.strides[i] != 0 {
                mask |= 1 << i;
                filled[i] = v.filled_size_va;
                size[i] = v.size.min(u32::MAX as u64) as u32;
            }
        }
        if mask == 0 {
            return Ok(());
        }
        let prims = crate::so::primitive_count(it.topology, count, instances);
        it.end_encoder();
        let (args, kernel) = match &so.app_gs {
            Some(g) if it.so_staging != 0 => {
                let mut bufs = [0u64; 4];
                for (i, b) in bufs.iter_mut().enumerate() {
                    *b = it.so[i].buffer_va;
                }
                (crate::so::gather_args(it.so_staging, filled, bufs, size, so.strides, mask, g, it.so_stats_gpu), k.gather())
            }
            Some(_) => return Ok(()),
            None => (crate::so::update_args(filled, size, so.strides, prims, so.verts, mask, it.so_info_gpu, it.so_stats_gpu), k.update()),
        };
        let (cpu, gpu) = up.alloc(&self.device, args.len() as u64, done, retire).ok_or("upload ring")?;
        unsafe { std::ptr::copy_nonoverlapping(args.as_ptr(), cpu, args.len()) };
        let enc = new_cenc(cb, "so_update").ok_or("no compute encoder")?;
        it.sync.internal(ProtocolObject::from_ref(&*enc));
        enc.setComputePipelineState(kernel);
        self.tset(gpu, 0);
        enc.setArgumentTable(Some(&self.table));
        enc.dispatchThreadgroups_threadsPerThreadgroup(MTLSize { width: 1, height: 1, depth: 1 }, MTLSize { width: 1, height: 1, depth: 1 });
        enc.endEncoding();
        Ok(())
    }

    /// Binds descriptor heaps and a fresh copy of the root arguments (`which`: 0 graphics, 1 compute).
    /// M4DX_TABLE_DIET: slots that hold these values already aren't written again. M4DX_BIND_DIET: root arguments
    /// with the bytes of the previous upload in the same command buffer reuse that upload.
    fn bind_root(&self, it: &mut Interp, which: usize, up: &mut UploadRing, done: u64, retire: u64) -> Result<(), &'static str> {
        use crate::calls::{set, K};
        if std::mem::take(&mut it.tab0_clobbered) {
            self.tab_forget(0);
        }
        let (heap, sheap) = it.heaps;
        if heap != 0 {
            set(K::TableHeap, self.tset_diet(heap, 0)); // kIRDescriptorHeapBindPoint
        }
        if sheap != 0 {
            set(K::TableHeap, self.tset_diet(sheap, 1)); // kIRSamplerHeapBindPoint
        }
        let root = &it.root[which];
        if !root.data.is_empty() {
            let last = &mut it.root_up[which];
            let same = last.gpu != 0 && last.retire == retire && last.bytes == root.data;
            set(K::RootUpload, same);
            let gpu = if same && bind_diet() {
                last.gpu
            } else {
                let (cpu, gpu) = up.alloc(&self.device, root.data.len() as u64, done, retire).ok_or("upload ring")?;
                unsafe { std::ptr::copy_nonoverlapping(root.data.as_ptr(), cpu, root.data.len()) };
                if bind_diet() || crate::calls::on() {
                    last.bytes.clear();
                    last.bytes.extend_from_slice(&root.data);
                    (last.gpu, last.retire) = (gpu, retire);
                }
                gpu
            };
            set(K::TableRoot, self.tset_diet(gpu, 2)); // kIRArgumentBufferBindPoint
            // Hull and domain shaders under emulation read the same root arguments from
            // kIRArgumentBufferHullDomainBindPoint (undocumented; found by vkd3d's
            // test_nop_tessellation_shaders reading tessellation factors from root constants). No other
            // pipeline reads slot 3, and every draw with an emulated one writes it here.
            if which == 0 && it.pipeline.as_ref().is_some_and(|p| p.emu.is_some()) {
                set(K::TableRoot, self.tset_diet(gpu, 3));
            }
        }
        Ok(())
    }

    /// Opens a render encoder for the bound render targets (Load/Store everything).
    fn begin_render(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp) -> bool {
        let rp = MTL4RenderPassDescriptor::new();
        let (mut w, mut h) = (u32::MAX, u32::MAX);
        let none: wire::m4dx_cmd_set_render_targets = unsafe { std::mem::zeroed() };
        let rts_v = it.rts.unwrap_or(none);
        let rts = &rts_v;
        let (mask, placeholders) = color_masks(it.rts.as_ref(), it.pipeline.as_deref());
        // Layered rendering: views covering several slices let SV_RenderTargetArrayIndex pick one.
        let mut layers = u32::MAX;
        // Pending clears taken over as Clear load actions: (colour slot or -1 for depth, clear, view size).
        let mut folded: Vec<(i32, PendingClear, u32, u32)> = Vec::new();
        // M4DX_CLEAR_FOLD=b: layered views whose slices' clears were all taken over (slot, clears, size, slices).
        let mut folded_layers: Vec<(usize, Vec<wire::m4dx_cmd_clear_rtv>, u32, u32, u32)> = Vec::new();
        // Attachments whose store action waits for the pass's end (MTLStoreActionUnknown).
        let mut dstore: Vec<crate::discard::PendingStore> = Vec::new();
        // Depth and stencil attachments set up below (for the stats count).
        let mut ds_bound = (false, false);
        for i in 0..rts.count.min(8) as usize {
            let v = &rts.rt[i];
            if mask & (1 << i) == 0 {
                continue;
            }
            let Some(tex) = (unsafe { handles::texture(v.texture) }) else { continue };
            layers = layers.min(v.slices.max(1));
            let att = unsafe { rp.colorAttachments().objectAtIndexedSubscript(i) };
            if let Some(r) = tex.rtc.as_deref() {
                r.used();
            }
            let twin = it.redirected.as_ref().and_then(|r| r.1.iter().find(|r| r.slot == i as u8)).and_then(|r| r.tex.rtc.as_deref()?.twin_attachment(v.format));
            match twin {
                Some(w) => att.setTexture(Some(&w)),
                None => att.setTexture(Some(&tex.attachment(v.format))),
            }
            att.setLevel(v.mip as _);
            set_layer(&att, &tex, v.slice);
            att.setLoadAction(MTLLoadAction::Load);
            att.setStoreAction(MTLStoreAction::Store);
            // Contents undefined since a DiscardResource (or aliasing barrier): nothing to load.
            if !it.undef.is_empty() {
                let src = it.undef.undefined(v.texture, v.mip, v.slice, v.slices, 1);
                if src != 0 {
                    if !crate::discard::force_load() {
                        // Where no draw writes, a compressed texture would keep undecodable contents (NaN: texinit.rs).
                        // Only those: the GPU skips empty tiles with DontCare (Hellblade: 1.3 % less GPU work).
                        if crate::texinit::clear_undefined(&tex) {
                            att.setLoadAction(MTLLoadAction::Clear);
                            att.setClearColor(MTLClearColor { red: 0.0, green: 0.0, blue: 0.0, alpha: 0.0 });
                        } else {
                            att.setLoadAction(MTLLoadAction::DontCare);
                        }
                    }
                    crate::passlog::ev(|| format!("N c{i} {:x} {} {} {}x{} {}/{}", v.texture, src, tex.mtl.pixelFormat().0, (tex.width >> v.mip).max(1), (tex.height >> v.mip).max(1), v.mip, v.slice));
                }
                it.undef.written(v.texture, v.mip, v.slice, v.slices, 1);
            }
            // Discarded later in this unit: the store action is decided when the pass ends.
            if !it.scan.is_empty() && crate::discard::stores() && it.scan.later(v.texture, it.pos) {
                att.setStoreAction(MTLStoreAction::Unknown);
                dstore.push(crate::discard::PendingStore { slot: i as u8, tex: v.texture, mip: v.mip, slice: v.slice, slices: v.slices, plane: 1, discarded: false, kind: 0 });
            }
            // A folded clear (below) wins over DontCare: it replaces the load action again.
            // A pending clear of exactly this view becomes the pass's load action.
            // M4DX_CLEAR_FOLD=b: pending clears of every slice of a layered view, all to one value, become its
            // Clear load action (it clears every layer of the pass, checked against `layers` below).
            if v.slices > 1 && clear_batch() {
                let first = it.pending_clears.iter().find_map(|p| match p {
                    PendingClear::Rtv(c) if c.texture == v.texture && c.mip == v.mip && c.slice == v.slice && c.dxgi_format == v.format && c.has_rect == 0 => Some(*c),
                    _ => None,
                });
                let all = first.filter(|f| {
                    (1..v.slices).all(|s| it.pending_clears.iter().any(|p| matches!(p, PendingClear::Rtv(c) if c.texture == v.texture && c.mip == v.mip && c.slice == v.slice + s && c.dxgi_format == v.format && c.has_rect == 0 && c.rgba.map(f32::to_bits) == f.rgba.map(f32::to_bits))))
                });
                if let Some(c) = all {
                    let mut taken = Vec::with_capacity(v.slices as usize);
                    it.pending_clears.retain(|p| {
                        let hit = matches!(p, PendingClear::Rtv(o) if o.texture == v.texture && o.mip == v.mip && o.slice >= v.slice && o.slice < v.slice + v.slices);
                        if hit {
                            taken.push(match p { PendingClear::Rtv(o) => *o, PendingClear::Dsv(_) => unreachable!() });
                        }
                        !hit
                    });
                    let f = att.texture().map_or(MTLPixelFormat::Invalid, |t| t.pixelFormat());
                    let cv = crate::formats::clear_color(f, c.rgba);
                    att.setLoadAction(MTLLoadAction::Clear);
                    att.setClearColor(MTLClearColor { red: cv[0], green: cv[1], blue: cv[2], alpha: cv[3] });
                    folded_layers.push((i, taken, (tex.width >> v.mip).max(1), (tex.height >> v.mip).max(1), v.slices));
                }
            }
            if v.slices <= 1 {
                if let Some(k) = it.pending_clears.iter().position(|p| matches!(p, PendingClear::Rtv(c) if c.texture == v.texture && c.mip == v.mip && c.slice == v.slice && c.dxgi_format == v.format)) {
                    if let PendingClear::Rtv(c) = it.pending_clears.remove(k) {
                        let f = att.texture().map_or(MTLPixelFormat::Invalid, |t| t.pixelFormat());
                        let cv = crate::formats::clear_color(f, c.rgba);
                        att.setLoadAction(MTLLoadAction::Clear);
                        att.setClearColor(MTLClearColor { red: cv[0], green: cv[1], blue: cv[2], alpha: cv[3] });
                        folded.push((i as i32, PendingClear::Rtv(c), (tex.width >> v.mip).max(1), (tex.height >> v.mip).max(1)));
                    }
                }
            }
            w = w.min((tex.width >> v.mip).max(1));
            h = h.min((tex.height >> v.mip).max(1));
        }
        if rts.has_depth != 0 {
            if let Some(tex) = unsafe { handles::texture(rts.depth.texture) } {
                let da = rp.depthAttachment();
                da.setTexture(Some(&tex.mtl));
                let dmip = rts.depth.mip.min(tex.mips.max(1) - 1);
                da.setLevel(dmip as _);
                da.setSlice(rts.depth.slice as _);
                layers = layers.min(rts.depth.slices.max(1));
                da.setLoadAction(MTLLoadAction::Load);
                da.setStoreAction(MTLStoreAction::Store);
                let has_stencil = tex.mtl.pixelFormat() == MTLPixelFormat::Depth32Float_Stencil8;
                ds_bound = (true, has_stencil);
                if has_stencil {
                    let sa = rp.stencilAttachment();
                    sa.setTexture(Some(&tex.mtl));
                    sa.setLevel(dmip as _);
                    sa.setSlice(rts.depth.slice as _);
                    sa.setLoadAction(MTLLoadAction::Load);
                    sa.setStoreAction(MTLStoreAction::Store);
                }
                // Undefined planes (DiscardResource / aliasing barrier): nothing to load. Only looked up
                // for views of mip 0; the others always load.
                let d = &rts.depth;
                if !it.undef.is_empty() {
                    let planes = if has_stencil { 3 } else { 1 };
                    for (bit, plane) in [(1u8, 'd'), (2u8, 's')] {
                        if d.mip != 0 || planes & bit == 0 {
                            continue;
                        }
                        let src = it.undef.undefined(d.texture, 0, d.slice, d.slices, bit);
                        if src != 0 {
                            if crate::discard::force_load() {
                            } else if bit == 1 { da.setLoadAction(MTLLoadAction::DontCare) } else { rp.stencilAttachment().setLoadAction(MTLLoadAction::DontCare) }
                            crate::passlog::ev(|| format!("N {plane} {:x} {} {} {}x{} 0/{}", d.texture, src, tex.mtl.pixelFormat().0, tex.width, tex.height, d.slice));
                        }
                    }
                    it.undef.written(d.texture, d.mip, d.slice, d.slices, planes);
                }
                if d.mip == 0 && !it.scan.is_empty() && crate::discard::stores() && it.scan.later(d.texture, it.pos) {
                    da.setStoreAction(MTLStoreAction::Unknown);
                    dstore.push(crate::discard::PendingStore { slot: crate::discard::SLOT_DEPTH, tex: d.texture, mip: 0, slice: d.slice, slices: d.slices, plane: 1, discarded: false, kind: 0 });
                    if has_stencil {
                        rp.stencilAttachment().setStoreAction(MTLStoreAction::Unknown);
                        dstore.push(crate::discard::PendingStore { slot: crate::discard::SLOT_STENCIL, plane: 2, ..dstore[dstore.len() - 1] });
                    }
                }
                // A folded clear (below) wins over DontCare.
                // A pending clear of exactly this depth view becomes the load action(s).
                if d.slices <= 1 && d.mip == 0 {
                    if let Some(k) = it.pending_clears.iter().position(|p| matches!(p, PendingClear::Dsv(c) if c.texture == d.texture && c.mip == 0 && c.slice == d.slice)) {
                        if let PendingClear::Dsv(c) = it.pending_clears.remove(k) {
                            if c.flags & 1 != 0 {
                                da.setLoadAction(MTLLoadAction::Clear);
                                da.setClearDepth(clear_depth_value(tex.mtl.pixelFormat(), c.depth));
                            }
                            if has_stencil && c.flags & 2 != 0 {
                                let sa = rp.stencilAttachment();
                                sa.setLoadAction(MTLLoadAction::Clear);
                                sa.setClearStencil(c.stencil);
                            }
                            folded.push((-1, PendingClear::Dsv(c), tex.width, tex.height));
                        }
                    }
                }
                w = w.min((tex.width >> dmip).max(1));
                h = h.min((tex.height >> dmip).max(1));
            }
        }
        // A Clear load action clears only the render area: a view larger than the pass (another
        // attachment is smaller) keeps Load, and its clear runs as a pass of its own first.
        for (slot, c, fw, fh) in folded {
            if (fw, fh) == (w, h) {
                crate::stats::count(crate::stats::CLEARS_FOLDED, 1);
                continue;
            }
            if slot >= 0 {
                unsafe { rp.colorAttachments().objectAtIndexedSubscript(slot as usize) }.setLoadAction(MTLLoadAction::Load);
            } else {
                rp.depthAttachment().setLoadAction(MTLLoadAction::Load);
                if rp.stencilAttachment().texture().is_some() {
                    rp.stencilAttachment().setLoadAction(MTLLoadAction::Load);
                }
            }
            it.pending_clears.insert(0, c);
        }
        for (slot, cs, fw, fh, n) in folded_layers {
            if (fw, fh) == (w, h) && n == layers {
                crate::stats::count(crate::stats::CLEARS_FOLDED, cs.len() as u64);
                continue;
            }
            unsafe { rp.colorAttachments().objectAtIndexedSubscript(slot) }.setLoadAction(MTLLoadAction::Load);
            for (k, c) in cs.into_iter().enumerate() {
                it.pending_clears.insert(k, PendingClear::Rtv(c));
            }
        }
        // DontCare loads that survived the folded clears (placeholders come below).
        if crate::stats::enabled() && crate::discard::mode() != 0 {
            let mut n = (0..8).filter(|&i| mask & (1 << i) != 0 && unsafe { rp.colorAttachments().objectAtIndexedSubscript(i) }.loadAction() == MTLLoadAction::DontCare).count();
            // Only attachments begin_render set up: the depth/stencil getters create descriptors, and a
            // pass with them touched measured ~4 % slower on the GPU (hzd4, M5 Max and M2 Pro).
            if ds_bound.0 && rp.depthAttachment().loadAction() == MTLLoadAction::DontCare {
                n += 1;
            }
            if ds_bound.1 && rp.stencilAttachment().loadAction() == MTLLoadAction::DontCare {
                n += 1;
            }
            if n != 0 {
                crate::stats::count(crate::stats::DONTCARE_LOAD, n as u64);
            }
        }
        if w == u32::MAX {
            // No attachments (UAV-only rendering): the pass covers the viewports, and the raster
            // sample count comes from the pipeline.
            let (mut vw, mut vh) = (0f32, 0f32);
            if let Some(v) = &it.viewports {
                for q in &v.vp[..v.count.clamp(1, 16) as usize] {
                    vw = vw.max(q.x + q.w);
                    vh = vh.max(q.y + q.h);
                }
            }
            w = (vw.ceil() as u32).clamp(1, 16384);
            h = (vh.ceil() as u32).clamp(1, 16384);
            let samples = it.pipeline.as_ref().map_or(1, |p| p.sample_count);
            unsafe { rp.setDefaultRasterSampleCount(samples as _) };
        }
        // Slots the pipeline writes but nothing is bound to (null RTVs): a placeholder.
        if placeholders != 0 {
            let p = it.pipeline.as_ref().unwrap();
            for i in 0..8 {
                if placeholders & (1 << i) == 0 {
                    continue;
                }
                let Some(fmt) = crate::formats::mtl_format(p.rt_formats[i]) else { continue };
                let Some(t) = self.device.placeholder(fmt, w, h, p.sample_count) else { continue };
                let att = unsafe { rp.colorAttachments().objectAtIndexedSubscript(i) };
                att.setTexture(Some(&t));
                att.setLoadAction(MTLLoadAction::DontCare);
                att.setStoreAction(MTLStoreAction::DontCare);
            }
        }
        rp.setRenderTargetWidth(w as _);
        rp.setRenderTargetHeight(h as _);
        if layers != u32::MAX && layers > 1 {
            rp.setRenderTargetArrayLength(layers as _);
        }
        // The segment's buffer is the region's; a list that has seen occlusion queries attaches
        // the region even with none active, so a BeginQuery inside the pass needn't end it.
        let vis = it.visibility.as_ref().map(|v| v.0.clone()).or_else(|| it.occlusion_seen.then(|| it.vis_region.as_ref().map(|r| r.0.clone())).flatten());
        if let Some(b) = &vis {
            unsafe { rp.setVisibilityResultBuffer(Some(b)) };
            rp.setVisibilityResultType(MTLVisibilityResultType::Accumulate);
        }
        // Clears this pass didn't take over run first: its draws may sample those textures.
        self.flush_clears(cb, it);
        let t = crate::stats::ops_enabled().then(std::time::Instant::now);
        crate::stats::enc_open(cb as *const _ as *const u8 as usize, "R");
        crate::timestamps::work();
        let Some(enc) = cb.renderCommandEncoderWithDescriptor(&rp) else { return false };
        crate::faultlog::pass(cb, &rp, crate::faultlog::Kind::Draw);
        if let Some(t) = t {
            crate::stats::op_time(crate::stats::OP_RENDER_OPEN, t.elapsed().as_nanos() as u64);
        }
        if crate::passlog::on() {
            let mut l = format!("R {w} {h}");
            // `Ra`: each attachment texture's sample count, storage mode, compression type, usage and size.
            let tx = |t: &ProtocolObject<dyn MTLTexture>| format!("{}:{}:{}:{:x}:{}x{}", t.sampleCount(), t.storageMode().0, t.compressionType().0, t.usage().0, t.width(), t.height());
            let mut x = String::from("Ra");
            let la = |a: MTLLoadAction| match a { MTLLoadAction::Load => "L", MTLLoadAction::Clear => "C", _ => "D" };
            let sa = |a: MTLStoreAction| match a { MTLStoreAction::Store => "S", MTLStoreAction::Unknown => "?", _ => "D" };
            for i in 0..8 {
                let att = unsafe { rp.colorAttachments().objectAtIndexedSubscript(i) };
                if let Some(t) = att.texture() {
                    let tex = if i < rts.count.min(8) as usize && mask & (1 << i) != 0 { rts.rt[i].texture } else { 0 };
                    l += &format!(" c{i}:{tex:x}:{}:{}:{}:{}{}", att.level(), att.slice() + att.depthPlane(), t.pixelFormat().0, la(att.loadAction()), sa(att.storeAction()));
                    x += &format!(" c{i}:{}", tx(&t));
                }
            }
            let da = rp.depthAttachment();
            if let Some(t) = da.texture() {
                l += &format!(" d:{:x}:{}:{}:{}:{}{}", rts.depth.texture, da.level(), da.slice(), t.pixelFormat().0, la(da.loadAction()), sa(da.storeAction()));
                x += &format!(" d:{}", tx(&t));
            }
            let st = rp.stencilAttachment();
            if st.texture().is_some() {
                l += &format!(" s:{}{}", la(st.loadAction()), sa(st.storeAction()));
            }
            if it.rts.as_ref().is_some_and(|r| r.has_depth & 6 != 0) {
                l += " ro";
            }
            crate::passlog::ev(|| l);
            crate::passlog::ev(|| x);
            crate::passlog::pass_start();
        }
        it.pl_draws = 0;
        it.sync.pass(ProtocolObject::from_ref(&*enc), &attachments(it.rts.as_ref()));
        if let Some((_, off, _)) = &it.visibility {
            unsafe { enc.setVisibilityResultMode_offset(MTLVisibilityResultMode::Counting, *off as _) };
        }
        // In-pass Begin/EndQuery needs the attached buffer to be the current region's.
        it.pass_vis = match (&vis, &it.vis_region) {
            (Some(b), Some(r)) => std::ptr::eq(&**b, &*r.0),
            _ => false,
        };
        it.rt_size = (w, h);
        it.pass_mask = mask as u16 | (placeholders as u16) << 8;
        it.pass_uav = false;
        it.pass_geo_uav = false;
        it.pass_geo_access = false;
        it.pass_uav_any = false;
        it.inpass_war = None;
        it.carried_frag_uav = false;
        it.dstore = dstore;
        it.hold_uav = false;
        it.enc = Some(enc);
        it.tab_bound = 0;
        it.rshadow = RenderShadow::default();
        true
    }

    /// M4DX_TS_INLINE: EndQuery(TIMESTAMP) inside the open encoder (the list's compute encoder or render
    /// pass, or the carried pass), which then ends as it would have; with none open, at the start of the
    /// next encoder (timestamps::inline). M4DX_TS_MERGE: it may share the previous stamp, or leave the render pass
    /// open (timestamps::merge). False: no GPU timestamps (the caller's fallback).
    fn stamp_inline(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp, dst: &Arc<crate::device::Buffer>, offset: u64) -> Result<bool, &'static str> {
        use crate::timestamps::InlineEnc;
        let Ok(ts) = self.device.timestamps.get_or_init(|| crate::timestamps::Timestamps::new(&self.device)) else {
            it.end_carry();
            return Ok(false);
        };
        let merge = crate::timestamps::merge();
        if merge != crate::timestamps::Merge::Off {
            // (An adopted ExecuteCommandLists encoder without work counts as none open.)
            let idle = it.enc.is_none() && it.carry.is_none() && (it.cenc.is_none() || it.ecl_cenc && it.pl_cops == 0);
            if idle && ts.reuse(cb, dst, offset)? {
                crate::passlog::ev(|| "J r".to_string());
                return Ok(true);
            }
            let held = if it.enc.is_some() { Some((&mut it.held, &mut it.stamped, it.pl_draws)) } else { it.carry.as_mut().map(|k| (&mut k.held, &mut k.stamped, k.draws)) };
            if let (true, None, Some((held, stamped, draws))) = (crate::timestamps::may_hold(merge, cb), &it.cenc, held) {
                *stamped = true;
                crate::passlog::ev(|| "J h".to_string());
                ts.hold(cb, held, draws, dst, offset)?;
                #[cfg(test)]
                JOINS.set((JOINS.get().0, JOINS.get().1 + 1));
                return Ok(true);
            }
        }
        let enc = if let Some(e) = &it.cenc {
            Some(InlineEnc::Compute(e))
        } else if let Some(e) = &it.enc {
            Some(InlineEnc::Render(e))
        } else {
            it.carry.as_ref().map(|k| InlineEnc::Render(&k.enc))
        };
        // M4DX_ENC_FOLD: the ExecuteCommandLists barrier's encoder, adopted by this list and still without work
        // (HZD starts lists with a timestamp): the stamp goes in and the encoder stays open, so the list's first
        // dispatch, copy or UAV clear still continues it. `write_in`'s fill keeps it from being dropped as empty if
        // nothing does. Once per encoder: a second stamp ends it as usual (4 stamps per encoder at most).
        let keep = it.ecl_cenc && it.pl_cops == 0 && !it.ecl_stamped && it.cenc.is_some();
        match enc {
            Some(enc) if keep => {
                crate::passlog::ev(|| "J k".to_string());
                ts.write_in_kept(cb, enc, dst, offset)?;
                it.ecl_stamped = true;
            }
            Some(enc) => {
                crate::passlog::ev(|| "J i".to_string());
                ts.write_in(cb, enc, dst, offset)?;
                it.end_carry();
                it.end_encoder();
            }
            None => {
                crate::passlog::ev(|| "J d".to_string());
                ts.defer(cb, dst, offset)?;
            }
        }
        Ok(true)
    }

    /// The first draw of a list continues the render pass the previous list of the call left open
    /// (`Carry`) instead of starting an identical one. Only for identical attachments, nothing between
    /// the two but state, draws-to-be and barriers that leave the attachments alone, and no visibility
    /// buffer. The list's pending barrier (its list-start rule and the barriers recorded before this
    /// draw) goes into the open encoder: as queue barriers when no draw of the pass could have written
    /// UAVs (the earlier draws then wrote only the attachments, which the barriers don't touch and the
    /// pass orders in API order), otherwise with Sync::in_pass's rules (a Fragment->Fragment encoder
    /// barrier, or no continuation where vertex work would have to wait for fragment work).
    fn adopt_carry(&self, it: &mut Interp, p: &Pipeline) -> bool {
        let Some(k) = it.carry.as_ref() else { return false };
        let rts_bytes = |r: &wire::m4dx_cmd_set_render_targets| unsafe { std::slice::from_raw_parts(r as *const _ as *const u8, size_of::<wire::m4dx_cmd_set_render_targets>()) }.to_vec();
        let same = it.rts.as_ref().is_some_and(|r| rts_bytes(r) == rts_bytes(&k.rts));
        if !same || pass_key(it.rts.as_ref(), Some(p)) != k.pass_mask || !it.pending_clears.is_empty() || it.occlusion_seen || it.visibility.is_some() {
            crate::passlog::ev(|| format!("Kx same={same} key={} clears={} occ={}", pass_key(it.rts.as_ref(), Some(p)) == k.pass_mask, it.pending_clears.len(), it.occlusion_seen));
            return false;
        }
        let enc = k.enc.clone();
        let mut war = k.war;
        let tail = k.sync.tail();
        it.sync.inherit(tail);
        let e: &ProtocolObject<dyn MTL4CommandEncoder> = ProtocolObject::from_ref(&*enc);
        if k.uav {
            // Only fragment work of the pass may have written UAVs: a Fragment->Fragment encoder barrier
            // orders them for this list's fragment work (Sync::in_pass). Vertex-side waits stay deferred
            // (geo_wait); a draw that takes one ends the pass first (prepare_draw, carried_frag_uav).
            // Waits deferred by this list's barriers so far: when they all came from UAV barriers and no
            // draw of the pass accessed UAVs from vertex-side stages, only draws whose vertex-side
            // stages access UAVs need to end the pass (hold_uav), as for a UAV barrier inside a pass.
            let recent = std::mem::replace(&mut it.sync.geo_recent, MTLStages::empty());
            let uav_only = !std::mem::take(&mut it.sync.recent_other);
            // Transitions kept in the pass at the end of the previous list: what they defer isn't in `recent`, and into
            // UNORDERED_ACCESS its next UAV-writing draw has to end it.
            let kept = (k.keep_due || k.war_due) && pass_war();
            let keep_war = k.keep_war || k.war_due;
            if kept && keep_war {
                crate::passlog::ev(|| "pw c".to_string());
            }
            if kept && keep_war || k.geo_uav || !it.sync.in_pass(e, inpass_split() && k.uav) {
                crate::passlog::ev(|| format!("Kx uav geo={}", k.geo_uav));
                return false;
            }
            if it.sync.inpass_rr && k.uav_any {
                crate::stats::count(crate::stats::INPASS_UAV, 1);
                crate::passlog::ev(|| format!("j c {} {} {} {}", k.uav as u8, k.uav_any as u8, k.geo_access as u8, k.draws));
            }
            if uav_only && !kept && !k.geo_access && uav_in_pass() {
                it.hold_uav |= !recent.is_empty();
            } else {
                it.carried_frag_uav = true;
            }
        } else {
            // Draws of the pass may have read UAVs (none wrote any) that this list's draws may write at
            // other pixels: the queue barriers don't order the pass's own draws (see Sync::in_pass).
            // M4DX_INPASS_SPLIT: the first draw that may write UAVs ends the pass (inpass_war).
            if k.uav_any {
                if let Some((after, before)) = it.sync.in_pass_render() {
                    crate::stats::count(crate::stats::INPASS_UAV, 1);
                    crate::passlog::ev(|| format!("j c 0 1 {} {}", k.geo_access as u8, k.draws));
                    if inpass_split() {
                        war = Some(war_or(war, (after, before)));
                    }
                }
            }
            // M4DX_PASS_WAR: this list's barriers go in as without the switch (no encoder barrier: that cost HZD's G-buffer
            // pass 2 % of the frame's GPU time and orders nothing here); only a draw that may write UAVs ends the pass.
            if k.war_due {
                if let Some((after, before)) = it.sync.view(1).filter(|t| t.1.intersects(Sync::RENDER)) {
                    let t = (after, before & Sync::RENDER);
                    war = Some(war_or(war, t));
                    crate::passlog::ev(|| format!("kw {:x} {:x}", t.0 .0, t.1 .0));
                }
            }
            if k.keep_due {
                // M4DX_PASS_KEEP: transitions kept at the end of the previous list are pending with this
                // list's barriers: all of them go in as Sync::keep_in_pass applies kept ones (queue barrier
                // plus encoder barrier; carry_in's rule plus the encoder barrier).
                let taken = it.sync.keep_in_pass(e);
                if let Some(t) = taken.filter(|_| k.keep_war) {
                    war = Some(war_or(war, t));
                    crate::passlog::ev(|| format!("kw {:x} {:x}", t.0 .0, t.1 .0));
                }
            } else {
                // Only for passes that go on because of M4DX_TS_MERGE or M4DX_EI_CARRY: the others stay as they were (it cost HZD's
                // G-buffer pass 2 % of the frame's GPU time).
                let new_join = k.stamped || it.op == wire::M4DX_OP_EXECUTE_INDIRECT;
                it.sync.carry_in(e, new_join);
            }
        }
        let k = it.carry.take().unwrap();
        crate::faultlog::pass_continues();
        it.sync.producer |= k.sync.producer;
        it.sync.geo_pass |= k.sync.geo_pass;
        for a in attachments(it.rts.as_ref()) {
            if a != 0 && !it.sync.attachments.contains(&a) {
                it.sync.attachments.push(a);
            }
        }
        if it.viewports.is_none() {
            // A new encoder's default viewport: the whole render target.
            enc.setViewport(MTLViewport { originX: 0.0, originY: 0.0, width: k.rt_size.0 as f64, height: k.rt_size.1 as f64, znear: 0.0, zfar: 1.0 });
        }
        it.enc = Some(k.enc);
        it.tab_bound = 0;
        it.rshadow = RenderShadow::default();
        it.rt_size = k.rt_size;
        it.pass_mask = k.pass_mask;
        it.pass_vis = false;
        it.pass_uav = k.uav;
        it.pass_geo_uav = k.geo_uav;
        it.pass_geo_access = k.geo_access;
        it.pass_uav_any = k.uav_any;
        it.inpass_war = war;
        it.hold_uav |= k.hold_uav;
        it.geo_war = k.geo_war;
        it.uav_out = k.uav_out;
        it.geo_again = k.geo_again;
        // The list set the same render targets again: a barrier on one of them ends the pass.
        it.rebound = true;
        it.pl_draws = k.draws;
        it.dstore = k.dstore;
        it.held = k.held;
        it.stamped = k.stamped;
        crate::stats::count(crate::stats::PASS_CARRIED, 1);
        #[cfg(test)]
        if it.op == wire::M4DX_OP_EXECUTE_INDIRECT {
            JOINS.set((JOINS.get().0 + 1, JOINS.get().1));
        }
        crate::passlog::ev(|| "K".to_string());
        true
    }

    /// Sets all render state and bindings for a draw. False if the draw must be skipped.
    fn prepare_draw(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp, up: &mut UploadRing, done: u64, retire: u64) -> bool {
        let Some(p) = it.pipeline.clone() else { return false };
        if p.skip {
            return false;
        }
        // M4DX_PSO_DEFER: waits for the compile (before any pass is opened for the draw); a failed one
        // drops the draw.
        let Some(base_state) = p.state.get() else { return false };
        if crate::env_flags::trace() {
            if let Some(rts) = &it.rts {
                let bound: Vec<(u32, u32)> = (0..rts.count.min(8) as usize).map(|i| (rts.rt[i].format, unsafe { handles::texture(rts.rt[i].texture) }.map_or(0, |t| t.dxgi_format))).collect();
                let want = &p.rt_formats[..bound.len()];
                if bound.iter().zip(want).any(|((v, _), w)| v != w) {
                    eprintln!("m4dx: draw with pipeline formats {:?} but render targets (rtv, resource) {:?}", want, bound);
                }
            }
        }
        // D3D12 writes RT i only if it is both bound and declared by the pipeline; Metal needs the
        // pass's attachments to match the pipeline, so a different set starts a new pass.
        if it.enc.is_some() && it.pass_mask != pass_key(it.rts.as_ref(), Some(&p)) {
            it.op = crate::stats::PASS_END_ATTACHMENTS;
            it.end_render();
        }
        if it.enc.is_none() && it.carry.is_some() && !self.adopt_carry(it, &p) {
            it.end_carry();
        }
        // A pass continued from the previous list whose fragment work may have written UAVs: vertex-side
        // work waiting for a barrier recorded since can't wait inside it (Fragment->Vertex isn't honoured
        // within a render encoder).
        if it.enc.is_some() && it.carried_frag_uav && p.geo_reads && it.sync.geo_pending() {
            it.op = wire::M4DX_OP_BARRIER;
            it.end_render();
        }
        // A UAV barrier was kept inside the pass (hold_uav): vertex-side UAV accesses can't wait in it.
        // The same for those that may read what has left UNORDERED_ACCESS since (`uav_out`).
        if it.enc.is_some() && !(it.hold_uav && p.geo_uav_access) && p.geo_reads && !it.uav_out.is_empty() && it.sync.geo_pending() {
            crate::passlog::ev(|| "pw out".to_string());
        }
        if it.enc.is_some() && (it.hold_uav && p.geo_uav_access || p.geo_reads && !it.uav_out.is_empty() && it.sync.geo_pending()) {
            it.op = wire::M4DX_OP_BARRIER;
            it.end_render();
        }
        if it.enc.is_some() && std::mem::take(&mut it.keep_due) {
            let taken = it.sync.keep_in_pass(ProtocolObject::from_ref(&**it.enc.as_ref().unwrap()));
            // Into UNORDERED_ACCESS: earlier draws of the pass may have read what a later one writes. The
            // first later draw that may write UAVs ends the pass and waits for the barrier again in the next
            // one (inpass_war, below).
            if let Some(t) = taken.filter(|_| std::mem::take(&mut it.keep_war)) {
                it.inpass_war = Some(war_or(it.inpass_war, t));
                crate::passlog::ev(|| format!("kw {:x} {:x}", t.0 .0, t.1 .0));
            }
        }
        if it.enc.is_some() && std::mem::take(&mut it.in_pass_due) {
            let split = it.inpass_split();
            if it.sync.in_pass(ProtocolObject::from_ref(&**it.enc.as_ref().unwrap()), split) {
                it.inpass_kept("d");
            } else {
                it.op = wire::M4DX_OP_BARRIER;
                it.end_render();
            }
        }
        // Vertex work of the pass may have read what this draw's vertex shader writes: no barrier in the pass orders those.
        if it.enc.is_some() && it.geo_war && p.geo_writes_uavs {
            let geometry = MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh;
            crate::passlog::ev(|| "pw geo".to_string());
            it.sync.need(geometry, geometry);
            it.op = wire::M4DX_OP_BARRIER;
            it.end_render();
        }
        // M4DX_INPASS_SPLIT: a barrier kept in the pass after draws that only read UAVs; this draw may
        // write them (at other pixels too): a new pass, waiting for the barrier again.
        if it.enc.is_some() && p.writes_uavs {
            if let Some((after, before)) = it.inpass_war {
                let geometry = MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh;
                it.sync.need(after, before | if p.geo_writes_uavs { geometry } else { MTLStages::empty() });
                crate::stats::count(crate::stats::INPASS_SPLIT, 1);
                crate::passlog::ev(|| format!("js w {:x} {:x}", after.0, before.0));
                it.op = wire::M4DX_OP_BARRIER;
                it.end_render();
            }
        }
        // M4DX_RT_COMPRESS_SELF: a draw that may read a compressed target it renders to draws into the target's twin.
        if crate::rtc::on() && crate::rtc::self_on() {
            let want = Self::self_reads(it, &p);
            let have = it.redirected.as_ref().map_or(0, |r| r.1.iter().fold(0u8, |m, r| m | 1 << r.slot));
            if it.enc.is_some() && want & !have != 0 {
                it.end_render();
            }
            if it.enc.is_none() && want != 0 {
                // With the slots the pass had before: draws that read one target and another in turn stay in one pass.
                self.redirect(cb, it, want | have);
            }
        }
        if it.enc.is_none() {
            it.end_compute();
            if self.prepare_pass_visibility(cb, it, up, done, retire).is_err() {
                it.redirected = None;
                return false;
            }
        }
        if it.enc.is_none() && !self.begin_render(cb, it) {
            it.redirected = None;
            return false;
        }
        it.pl_draws += 1;
        it.stamped = false;
        it.pass_uav |= p.writes_uavs;
        it.pass_geo_uav |= p.geo_writes_uavs;
        it.sync.note_draw_uavs(p.geo_uav_access, p.uav_access);
        it.pass_geo_access |= p.geo_uav_access;
        if crate::passlog::on() && p.geo_reads {
            let (hash, data) = it.root[0].sig.as_ref().map_or((0, &[][..]), |s| (s.ir.1, &it.root[0].data[..]));
            let mut k = Vec::new();
            crate::uavres::resolve(&p.rr_geo, hash, data, &mut k);
            crate::passlog::ev(|| format!("Vr {}", k.iter().map(|k| format!("{k:x}")).collect::<Vec<_>>().join(" ")));
        }
        if crate::passlog::on() && p.uav_access {
            crate::passlog::ev(|| format!("Du {:016x} {:016x} {} {} {}", p.shader_hashes[0], p.shader_hashes[1], p.geo_uav_access as u8, p.geo_writes_uavs as u8, p.writes_uavs as u8));
        }
        it.pass_uav_any |= p.uav_access;
        crate::passlog::draw_pso(p.shader_hashes);
        crate::faultlog::draw(cb, p.shader_hashes);
        let t_state = crate::stats::ops_enabled().then(std::time::Instant::now);
        // Into UNORDERED_ACCESS inside this pass: its own earlier draws may read the resource, which the queue barrier
        // this draw takes doesn't cover. The wait comes back when the pass ends (geo_again).
        let geo = (pass_war() && it.inpass_war.is_some() && p.geo_reads && it.sync.geo_pending()).then(|| (it.sync.geo_wait, it.sync.geo_res.clone()));
        let enc = it.enc.as_ref().unwrap();
        let any_args = it.rr_any_args;
        let root = &it.root[0];
        it.sync.draw(ProtocolObject::from_ref(&**enc), p.geo_reads, |k| {
            // ExecuteIndirect with per-command root arguments: unknown.
            if any_args {
                k.push(crate::uavres::ANY);
                return;
            }
            let (hash, data) = root.sig.as_ref().map_or((0, &[][..]), |s| (s.ir.1, &root.data[..]));
            crate::uavres::resolve(&p.rr_geo, hash, data, k);
        });
        if let Some((wait, res)) = geo {
            if !wait.is_empty() && it.sync.geo_wait.is_empty() {
                it.geo_again.push((0, wait));
            }
            it.geo_again.extend(res.into_iter().filter(|e| !it.sync.geo_res.contains(e)));
        }
        if crate::rtc::on() && p.rtc_ps.access {
            Self::rtc_feedback(it, &p);
        }
        // m4dx_cmd_set_render_targets.has_depth bits 1-2: the DSV's read-only depth/stencil flags.
        let ro = it.rts.as_ref().map_or(0, |r| (r.has_depth >> 1) & 3) as usize;
        // A pipeline created with DSVFormat UNKNOWN takes the bound DSV's format (a variant).
        let variant = p.depth_variants.as_ref().and_then(|v| {
            let r = it.rts.as_ref().filter(|r| r.has_depth & 1 != 0)?;
            let f = unsafe { handles::texture(r.depth.texture) }?.mtl.pixelFormat();
            Some((v.state(&self.device, f)?, v.depth_stencil[ro].as_ref()))
        });
        // Render state, in the same order as always. M4DX_STATE_DIET leaves out what the open render
        // encoder has already (`rshadow`, reset when an encoder opens or a pass is continued); off, every
        // call is made. M4DX_STATS_CALLS counts the sets of what is already set.
        let sd = state_diet();
        let track = sd || crate::calls::on();
        {
            use crate::calls::{set, K};
            let (st, ds): (&ProtocolObject<dyn MTLRenderPipelineState>, Option<&ProtocolObject<dyn MTLDepthStencilState>>) = match &variant {
                Some((s, d)) => (s, d.map(|d| &**d)),
                None => (base_state, p.depth_stencil[ro].as_deref()),
            };
            let sh = &mut it.rshadow;
            let a = st as *const _ as *const () as usize;
            let same = track && sh.pso == a;
            set(K::RenderPso, same);
            if !(same && sd) {
                enc.setRenderPipelineState(st);
            }
            if let Some(d) = ds {
                let a = d as *const _ as *const () as usize;
                let same = track && sh.dss == a;
                set(K::Dss, same);
                if !(same && sd) {
                    enc.setDepthStencilState(Some(d));
                }
                sh.dss = a;
            } else {
                // This pipeline doesn't keep the older depth state alive: its address may come back as another's.
                sh.dss = 0;
            }
            let raster = Some((p.cull.0, p.front_ccw, p.fill.0));
            let same_raster = track && sh.raster == raster;
            for _ in 0..3 {
                set(K::Raster, same_raster);
            }
            if !(same_raster && sd) {
                enc.setCullMode(p.cull);
                enc.setFrontFacingWinding(if p.front_ccw { MTLWinding::CounterClockwise } else { MTLWinding::Clockwise });
                enc.setTriangleFillMode(p.fill);
            }
            let bias = it.depth_bias;
            let bb = Some([bias.0.to_bits(), bias.1.to_bits(), bias.2.to_bits()]);
            let same = track && sh.bias == bb;
            set(K::Bias, same);
            if !(same && sd) {
                enc.setDepthBias_slopeScale_clamp(bias.0, bias.1, bias.2);
            }
            let clip = Some(p.depth_clip);
            let same = track && sh.clip == clip;
            set(K::Raster, same);
            if !(same && sd) {
                enc.setDepthClipMode(if p.depth_clip { MTLDepthClipMode::Clip } else { MTLDepthClipMode::Clamp });
            }
            let b = it.blend_factor;
            let bl = Some(b.map(f32::to_bits));
            let same = track && sh.blend == bl;
            set(K::Blend, same);
            if !(same && sd) {
                enc.setBlendColorRed_green_blue_alpha(b[0], b[1], b[2], b[3]);
            }
            let same = track && sh.stencil == Some(it.stencil_ref);
            set(K::Stencil, same);
            if !(same && sd) {
                enc.setStencilFrontReferenceValue_backReferenceValue(it.stencil_ref.0, it.stencil_ref.1);
            }
            (sh.pso, sh.raster, sh.bias, sh.clip, sh.blend, sh.stencil) = (a, raster, bb, clip, bl, Some(it.stencil_ref));
            if sd && !sh.keep.as_ref().is_some_and(|k| Arc::ptr_eq(k, &p)) {
                // Keeps the pipeline (and its variants) alive, so `pso`/`dss` can't come back as another's.
                sh.keep = Some(p.clone());
            }
        }
        // Neither viewports nor scissors were recorded since this encoder's last draw: nothing to compute.
        if !(sd && it.rshadow.views) {
            self.set_views(it, track, sd);
        } else {
            crate::calls::set(crate::calls::K::Viewports, true);
            crate::calls::set(crate::calls::K::Scissors, true);
        }
        crate::stats::lap(t_state, crate::stats::OP_DRAW_STATE);
        let t_bind = crate::stats::ops_enabled().then(std::time::Instant::now);
        let stages = if p.emu.is_some() {
            // Emulated pipelines fetch vertices in software: an IRRuntimeVertexBuffers array
            // ({ address, length, stride } per input slot) at kIRVertexBufferBindPoint.
            let Some((cpu, gpu)) = up.alloc(&self.device, 31 * 16, done, retire) else { return false };
            for (i, vb) in it.vbs.iter().enumerate().take(31) {
                let e: [u64; 2] = [vb.gpu_va, vb.size as u64 | (vb.stride as u64) << 32];
                unsafe { std::ptr::write_unaligned((cpu as *mut [u64; 2]).add(i), e) };
            }
            self.tset(gpu, VERTEX_BUFFER_BASE);
            MTLRenderStages::Object | MTLRenderStages::Mesh | MTLRenderStages::Fragment
        } else {
            // Only the slots the pipeline fetches from; no other is read.
            let mut slots = p.vb_slots;
            while slots != 0 {
                let i = slots.trailing_zeros() as usize;
                slots &= slots - 1;
                let vb = &it.vbs[i];
                let (va, stride) = if vb.gpu_va != 0 {
                    (vb.gpu_va, vb.stride as u64)
                } else {
                    // No view: the fetch reads 0. The slot would still hold an earlier draw's buffer, freed since perhaps.
                    let Some(zeros) = self.device.null_vertices() else { return false };
                    (zeros, 0)
                };
                crate::calls::set(crate::calls::K::TableVb, self.tset_stride_diet(va, stride, VERTEX_BUFFER_BASE + i));
            }
            MTLRenderStages::Vertex | MTLRenderStages::Fragment
        };
        if self.bind_root(it, 0, up, done, retire).is_err() {
            return false;
        }
        if p.so.is_some() && self.so_bind(it, &p, up, done, retire).is_err() {
            return false;
        }
        self.bind_render_table(it, stages);
        crate::stats::lap(t_bind, crate::stats::OP_DRAW_BIND);
        it.sync.geo_drawn = true;
        true
    }

    /// Sets the recorded viewports and scissor rects on the open render encoder. Their inputs are the two records and the
    /// size of the render targets, which is fixed while an encoder is open (`RenderShadow::views`).
    fn set_views(&self, it: &mut Interp, track: bool, sd: bool) {
        let enc = it.enc.as_ref().unwrap();
        // Viewports and scissor rects in stack arrays (no allocation per draw).
        if let Some(v) = &it.viewports {
            let n = v.count.clamp(1, 16) as usize;
            let mut vps = [MTLViewport { originX: 0.0, originY: 0.0, width: 0.0, height: 0.0, znear: 0.0, zfar: 0.0 }; 16];
            for (i, d) in vps.iter_mut().enumerate().take(n) {
                let q = &v.vp[i];
                *d = MTLViewport { originX: q.x as f64, originY: q.y as f64, width: q.w as f64, height: q.h as f64, znear: q.min_depth as f64, zfar: q.max_depth as f64 };
            }
            let same = track && same_bytes(&mut it.rshadow.viewports, &vps[..n]);
            crate::calls::set(crate::calls::K::Viewports, same);
            if !(same && sd) {
                unsafe { enc.setViewports_count(std::ptr::NonNull::new(vps.as_mut_ptr()).unwrap(), n) };
            }
        }
        // D3D12 always scissors; Metal rects must lie inside the render target.
        let (w, h) = (it.rt_size.0 as i64, it.rt_size.1 as i64);
        let mut rects = [MTLScissorRect { x: 0, y: 0, width: 0, height: 0 }; 16];
        // As many as viewports, as Metal wants it. Rects that weren't set are empty in the record (D3D12: disabled).
        let n_views = it.viewports.as_ref().map_or(1, |v| v.count.clamp(1, 16) as usize);
        let n_rects = match &it.scissors {
            Some(s) => {
                let n = n_views;
                for (i, d) in rects.iter_mut().enumerate().take(n) {
                    let r = &s.rect[i];
                    let (mut l, mut t, mut rr, mut b) = (r.left as i64, r.top as i64, r.right as i64, r.bottom as i64);
                    // D3D12 also clips to the viewport, with its edges truncated to whole pixels
                    // (a viewport ending at x = 33.75 doesn't cover the pixel centred at 33.5);
                    // Metal rasterizes up to the exact edge.
                    if let Some(v) = it.viewports.as_ref().filter(|v| (i as u32) < v.count) {
                        let q = &v.vp[i];
                        let (x0, x1) = (q.x.min(q.x + q.w).floor() as i64, q.x.max(q.x + q.w).floor() as i64);
                        let (y0, y1) = (q.y.min(q.y + q.h).floor() as i64, q.y.max(q.y + q.h).floor() as i64);
                        (l, t, rr, b) = (l.max(x0), t.max(y0), rr.min(x1), b.min(y1));
                    }
                    let (l, t) = (l.clamp(0, w), t.clamp(0, h));
                    let (rr, b) = (rr.clamp(l, w), b.clamp(t, h));
                    *d = MTLScissorRect { x: l as _, y: t as _, width: (rr - l) as _, height: (b - t) as _ };
                }
                n
            }
            None => n_views,
        };
        let same = track && same_bytes(&mut it.rshadow.scissors, &rects[..n_rects]);
        crate::calls::set(crate::calls::K::Scissors, same);
        if !(same && sd) {
            unsafe { enc.setScissorRects_count(std::ptr::NonNull::new(rects.as_mut_ptr()).unwrap(), n_rects) };
        }
        it.rshadow.views = true;
    }

    /// Shaders that read SV_VertexID/SV_InstanceID bases get MSC's draw parameters: the draw
    /// arguments at kIRArgumentBufferDrawArgumentsBindPoint (4) and the index type (0 = not
    /// indexed, MTLIndexType + 1) at kIRArgumentBufferUniformsBindPoint (5), as the runtime
    /// header's IRRuntimeDraw(Indexed)Primitives do.
    fn bind_draw_params(&self, it: &mut Interp, up: &mut UploadRing, done: u64, retire: u64, args: [u32; 5], index_type: u16) {
        if !it.pipeline.as_ref().is_some_and(|p| p.needs_draw_params) {
            return;
        }
        let Some((cpu, gpu)) = up.alloc(&self.device, 32, done, retire) else { return };
        unsafe {
            std::ptr::write_bytes(cpu, 0, 32);
            std::ptr::copy_nonoverlapping(args.as_ptr() as *const u8, cpu, 20);
            std::ptr::write_unaligned(cpu.add(24) as *mut u16, index_type);
        }
        self.tset(gpu, 4);
        self.tset(gpu + 24, 5);
        self.bind_render_table(it, MTLRenderStages::Vertex | MTLRenderStages::Fragment);
    }

    /// Binds `table` to the open render encoder at `stages`; M4DX_TABLE_DIET leaves out a bind the
    /// encoder has already (Metal reads the table's contents at each draw).
    fn bind_render_table(&self, it: &mut Interp, stages: MTLRenderStages) {
        let same = it.tab_bound & stages.0 == stages.0;
        crate::calls::set(crate::calls::K::BindRender, same);
        if !(same && table_diet()) {
            it.enc.as_ref().unwrap().setArgumentTable_atStages(&self.table, stages);
            it.tab_bound |= stages.0;
        }
    }

    /// Binds `table` to the open compute encoder (`it.cenc`), unless it is bound already (M4DX_TABLE_DIET).
    fn bind_compute_table(&self, it: &mut Interp, enc: &ProtocolObject<dyn MTL4ComputeCommandEncoder>) {
        crate::calls::set(crate::calls::K::BindCompute, it.ctab_bound);
        if !(it.ctab_bound && table_diet()) {
            enc.setArgumentTable(Some(&self.table));
            it.ctab_bound = true;
        }
    }
}

/// Metal's maximum visibility-result buffer offset (bytes, Apple GPUs).
const VIS_MAX_OFFSET: u64 = 256 << 10;
/// Occlusion segment slots per visibility region (8 bytes each; two per in-pass query, so a pass ends after
/// about half as many queries). M4DX_VIS_SLOTS overrides (debugging).
fn vis_slots() -> u64 {
    static V: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_VIS_SLOTS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(1024).clamp(16, VIS_MAX_OFFSET / 8))
}
/// Occlusion queries per render pass (occlusion.rs; 24 bytes each), or steps with M4DX_QOPS=serial. M4DX_QOPS_CAP overrides.
fn qops_cap() -> u32 {
    static V: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_QOPS_CAP").ok().and_then(|v| v.parse().ok()).unwrap_or(1024))
}

/// M4DX_QOPS=serial: a pass's occlusion arithmetic as a list of steps that one GPU thread walks (`query_ops`), as
/// before 2026-12-24, instead of one record and one thread per query (`query_sum`), for A/B runs.
fn qops_serial() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_QOPS").is_ok_and(|v| v.trim() == "serial"))
}

/// Occlusion-query work recorded while a render pass stays open, run when the pass ends: a 16-byte header (address of
/// what follows, count) and the records of `recs`, or with M4DX_QOPS=serial the steps, in upload memory.
struct QueryOps {
    cb: Retained<ProtocolObject<dyn MTL4CommandBuffer>>,
    pso: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    table: Retained<ProtocolObject<dyn MTL4ArgumentTable>>,
    cpu: *mut u8,
    gpu: u64,
    /// Steps written (M4DX_QOPS=serial).
    n: u32,
    /// None: M4DX_QOPS=serial.
    recs: Option<crate::occlusion::Recs>,
}

impl QueryOps {
    fn len(&self) -> u32 {
        self.recs.as_ref().map_or(self.n, |r| r.len())
    }

    /// BeginQuery: the query (`size` bytes) counts from zero.
    fn begin(&mut self, q: u64, size: u32) {
        match &mut self.recs {
            Some(r) => r.begin(q),
            None => self.push(0, size, q, 0),
        }
    }

    /// The segment counted at `seg` ended while `q` was active.
    fn add(&mut self, q: u64, seg: u64) {
        match &mut self.recs {
            Some(r) => r.add(q, seg),
            None => self.push(1, 8, seg, q),
        }
    }

    /// EndQuery of a binary query.
    fn boolean(&mut self, q: u64) {
        match &mut self.recs {
            Some(r) => r.boolean(q),
            None => self.push(2, 8, q, 0),
        }
    }

    /// Writes the records out. Returns the number of threads to run.
    fn finish(&self) -> u32 {
        let Some(r) = self.recs.as_ref().map(|r| r.as_slice()) else { return 1 };
        unsafe { std::ptr::copy_nonoverlapping(r.as_ptr() as *const u8, self.cpu.add(16), size_of_val(r)) };
        r.len() as u32
    }

    fn push(&mut self, kind: u32, size: u32, a: u64, b: u64) {
        let mut op = [0u8; 24];
        op[..4].copy_from_slice(&kind.to_le_bytes());
        op[4..8].copy_from_slice(&size.to_le_bytes());
        op[8..16].copy_from_slice(&a.to_le_bytes());
        op[16..].copy_from_slice(&b.to_le_bytes());
        unsafe {
            std::ptr::copy_nonoverlapping(op.as_ptr(), self.cpu.add(16 + 24 * self.n as usize), 24);
            self.n += 1;
            std::ptr::copy_nonoverlapping(self.n.to_le_bytes().as_ptr(), self.cpu.add(8), 4);
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum PendingClear {
    Rtv(wire::m4dx_cmd_clear_rtv),
    Dsv(wire::m4dx_cmd_clear_dsv),
}

impl PendingClear {
    fn texture(&self) -> u64 {
        match self {
            PendingClear::Rtv(c) => c.texture,
            PendingClear::Dsv(c) => c.texture,
        }
    }
}

/// `M4DX_DEFER_CLEARS=0`: every clear is its own render pass (the old path), for A/B runs.
/// M4DX_SAME_RTS=0: rebinding the open pass's render targets ends it, as before.
fn same_rts() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| !std::env::var("M4DX_SAME_RTS").is_ok_and(|v| v == "0"))
}

/// The two records bind the same views (only the bound slots are compared).
fn same_views(a: &wire::m4dx_cmd_set_render_targets, b: &wire::m4dx_cmd_set_render_targets) -> bool {
    let v = |x: &wire::m4dx_rt_view, y: &wire::m4dx_rt_view| {
        x.texture == y.texture && x.format == y.format && x.mip == y.mip && x.slice == y.slice && x.slices == y.slices
    };
    let n = a.count.min(8) as usize;
    a.count == b.count
        && a.has_depth == b.has_depth
        && (0..n).all(|i| v(&a.rt[i], &b.rt[i]))
        && (a.has_depth & 1 == 0 || v(&a.depth, &b.depth))
}

/// The record binds `texture` as a render target or depth-stencil view.
fn binds(r: &wire::m4dx_cmd_set_render_targets, texture: u64) -> bool {
    texture != 0
        && (r.rt[..r.count.min(8) as usize].iter().any(|v| v.texture == texture)
            || (r.has_depth & 1 != 0 && r.depth.texture == texture))
}

/// The transition `c` (of subresource `sub`, u32::MAX: all) takes an attachment the record binds out of its attachment-only
/// states, or back into them: shaders or copies read it on one side. D3D12 allows that with the view still bound:
/// DEPTH_WRITE -> DEPTH_READ | PIXEL_SHADER_RESOURCE, then draws without depth writes that test and sample the depth. What the
/// open Metal pass drew is only in tile memory until it ends, so no barrier inside it makes that readable.
fn leaves_attachment(r: &wire::m4dx_cmd_set_render_targets, c: &wire::m4dx_cmd_barrier, sub: u32) -> bool {
    // RENDER_TARGET, DEPTH_WRITE, DEPTH_READ
    let only = |s: u32| s != 0 && s & !0x34 == 0;
    if only(c.state_before) && only(c.state_after) {
        return false;
    }
    let shape = (sub != u32::MAX).then(|| unsafe { handles::texture(c.texture) }).flatten().map(|t| (t.mips.max(1), if t.ty == MTLTextureType::Type3D { 0 } else { t.array.max(1) }));
    let depth = (r.has_depth & 1 != 0).then_some(&r.depth);
    r.rt[..r.count.min(8) as usize].iter().chain(depth).any(|v| v.texture == c.texture && view_has(v, sub, shape))
}

/// The view covers subresource `sub` (u32::MAX: all) of a texture with (mips, layers; 0 layers: 3D), as far as known.
fn view_has(v: &wire::m4dx_rt_view, sub: u32, shape: Option<(u32, u32)>) -> bool {
    match shape {
        Some((mips, layers)) if sub != u32::MAX => {
            v.mip == sub % mips && (layers == 0 || (v.slice..v.slice.saturating_add(v.slices.max(1))).contains(&(sub / mips % layers)))
        }
        _ => true,
    }
}

fn defer_clears() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| !std::env::var("M4DX_DEFER_CLEARS").is_ok_and(|v| v == "0"))
}

/// Commands that never read or write a texture's contents: pending clears can stay pending.
fn clear_neutral(op: u32) -> bool {
    matches!(
        op,
        wire::M4DX_OP_NOP
            | wire::M4DX_OP_SET_BLEND_FACTOR
            | wire::M4DX_OP_SET_DEPTH_BIAS
            | wire::M4DX_OP_SET_DESCRIPTOR_HEAPS
            | wire::M4DX_OP_SET_INDEX_BUFFER
            | wire::M4DX_OP_SET_PIPELINE
            | wire::M4DX_OP_SET_RENDER_TARGETS
            | wire::M4DX_OP_SET_ROOT_CONSTANTS
            | wire::M4DX_OP_SET_ROOT_DESCRIPTOR
            | wire::M4DX_OP_SET_ROOT_SIGNATURE
            | wire::M4DX_OP_SET_ROOT_TABLE
            | wire::M4DX_OP_SET_SCISSORS
            | wire::M4DX_OP_SET_STENCIL_REF
            | wire::M4DX_OP_SET_STENCIL_REFS
            | wire::M4DX_OP_SET_TOPOLOGY
            | wire::M4DX_OP_SET_VERTEX_BUFFERS
            | wire::M4DX_OP_SET_VIEWPORTS
            // A clear followed by a discard may still fold: Clear is a valid "undefined".
            | wire::M4DX_OP_DISCARD
            // Draws flush in begin_render (the pass may sample a cleared texture it doesn't bind).
            | wire::M4DX_OP_DRAW
            | wire::M4DX_OP_DRAW_INDEXED
    )
}

/// Primitives a draw of `n` vertices assembles (D3D_PRIMITIVE_TOPOLOGY; clear.rs pstats_prims).
fn pstats_prims(topology: u32, n: u32) -> u32 {
    match topology {
        1 => n,
        2 => n / 2,
        3 => n.saturating_sub(1),
        4 => n / 3,
        5 => n.saturating_sub(2),
        10 => n / 4,
        11 => n.saturating_sub(3),
        12 => n / 6,
        13 => if n >= 6 { (n - 4) / 2 } else { 0 },
        33..=64 => n / (topology - 32),
        _ => 0,
    }
}

/// Per-command-list state of the reference interpreter.
#[derive(Default)]
struct Interp {
    rts: Option<wire::m4dx_cmd_set_render_targets>,
    pipeline: Option<Arc<Pipeline>>,
    compute: Option<Arc<ComputePipeline>>,
    viewports: Option<wire::m4dx_cmd_set_viewports>,
    scissors: Option<wire::m4dx_cmd_set_scissors>,
    topology: u32,
    vbs: [wire::m4dx_vertex_buffer_view; 32],
    enc: Option<Retained<ProtocolObject<dyn MTL4RenderCommandEncoder>>>,
    /// Open compute encoder of consecutive dispatches (encode_dispatch).
    cenc: Option<Retained<ProtocolObject<dyn MTL4ComputeCommandEncoder>>>,
    rt_size: (u32, u32),
    /// Colour attachments of the open render pass: slots bound and declared by the pipeline (low
    /// byte), placeholder slots declared but unbound (high byte).
    pass_mask: u16,
    ib: wire::m4dx_cmd_set_index_buffer,
    heaps: (u64, u64),
    blend_factor: [f32; 4],
    /// Front and back stencil reference values.
    stencil_ref: (u32, u32),
    /// Depth-bias state (bias, slope scale, clamp): the bound pipeline's, or RSSetDepthBias's.
    depth_bias: (f32, f32, f32),
    /// Occlusion queries: render passes count passed samples into the current segment's slot
    /// (buffer, offset, GPU address). Every Begin/EndQuery closes the segment and adds its count
    /// to each query active during it (`occlusion`, slot addresses), so queries may overlap.
    visibility: Option<(Retained<ProtocolObject<dyn MTLBuffer>>, u64, u64)>,
    occlusion: Vec<u64>,
    /// Zeroed segment slots (buffer, offset, GPU address, slots used of VIS_SLOTS) that segments
    /// are taken from. Once the list has seen an occlusion query (`occlusion_seen`), every render
    /// pass gets the region as its visibility buffer (`pass_vis`), so Begin/EndQuery inside the
    /// pass only move the counting offset and defer their compute work to `qops`.
    vis_region: Option<(Retained<ProtocolObject<dyn MTLBuffer>>, u64, u64, u64)>,
    occlusion_seen: bool,
    pass_vis: bool,
    qops: Option<QueryOps>,
    /// Subresources whose contents are undefined (M4DX_OP_DISCARD), for DontCare load actions.
    undef: crate::discard::Undef,
    /// Discards later in this unit (list, or call in M4DX_ENCODE_ASYNC=queue), for DontCare store actions.
    scan: crate::discard::Scan,
    /// Position of the record being encoded in the unit (`discard::Scan`).
    pos: u32,
    /// Attachments of the open render pass whose store action is decided when it ends.
    dstore: Vec<crate::discard::PendingStore>,
    /// Full-view ClearRenderTargetView/ClearDepthStencilView not encoded yet: the next render pass
    /// that binds exactly that view starts with a Clear load action instead of a pass of its own.
    /// Anything else that may touch the texture flushes them first (flush_clears).
    pending_clears: Vec<PendingClear>,
    /// Root arguments: [graphics, compute].
    root: [RootState; 2],
    /// SetPredication's condition holds: predicated commands are skipped.
    predicate_skip: bool,
    /// The draw being prepared is an ExecuteIndirect one with per-command root arguments
    /// (M4DX_RR_NARROW: its resources are unknown).
    rr_any_args: bool,
    /// SOSetTargets.
    so: [wire::m4dx_so_view; 4],
    /// CPU and GPU addresses of the current SO draw's info buffer (so_bind), for per-draw flags.
    so_info: usize,
    so_info_gpu: u64,
    /// SO statistics counters of this list (u64 written, u64 needed; GPU address), from the first
    /// SO_STATISTICS BeginQuery on.
    so_stats_gpu: u64,
    /// Vertex or index count and instances of the draw being prepared (sizes the SO staging buffer).
    so_draw: (u32, u32),
    /// SO after an application GS: the current draw's staging buffer (GPU address; sogs.rs).
    so_staging: u64,
    so_stats: Option<(Retained<ProtocolObject<dyn MTLBuffer>>, u64)>,
    /// Active pipeline-statistics queries: (slot GPU address, u64 words, `pstats_cpu` at BeginQuery).
    /// PSInvocations comes from the occlusion machinery (slot + 56 is an active occlusion address);
    /// counts known at encode time accumulate in `pstats_cpu` and are added at EndQuery; indirect
    /// draws and dispatches add theirs on the GPU (pstats_indirect).
    pstats: Vec<(u64, u32, [u64; 14])>,
    pstats_cpu: [u64; 14],
    /// Synchronisation between this list's encoders.
    sync: Sync,
    /// Opcode being encoded (or a stats::PASS_END_* reason): what ended a render pass, for M4DX_STATS.
    op: u32,
    /// M4DX_PASSLOG: draws in the open render pass, commands in the open compute encoder.
    pl_draws: u32,
    pl_cops: u32,
    /// Some draw in the open render pass may have written UAVs (Pipeline::writes_uavs).
    pass_uav: bool,
    /// Some draw in the open render pass may have written UAVs from vertex-side stages.
    pass_geo_uav: bool,
    /// The open render pass was continued from the previous list (adopt_carry) with UAV writes in it.
    carried_frag_uav: bool,
    /// The previous list's render pass, still open (M4DX_ENCODE_ASYNC=queue): continued by this list's
    /// first draw (adopt_carry) or ended before anything else that needs an encoder.
    carry: Option<Carry>,
    /// The open render pass was kept across a SetRenderTargets of the same views, or continued from
    /// the previous list (adopt_carry).
    rebound: bool,
    /// Some draw in the open render pass may access UAVs from vertex-side stages (declared UAVs).
    pass_geo_access: bool,
    /// Some draw in the open render pass may access UAVs from any stage (Pipeline::uav_access):
    /// M4DX_INPASS_SPLIT ends the pass at a barrier that would otherwise order them inside it.
    pass_uav_any: bool,
    /// M4DX_INPASS_SPLIT: a barrier kept in the open pass after draws that only read UAVs, (after, before)
    /// stages: a later draw of the pass that may write UAVs ends it and waits for them in the next pass.
    inpass_war: Option<(MTLStages, MTLStages)>,
    /// Deferred geometry waits of UAV barriers applied inside the open render pass (`M4DX_OP_BARRIER`):
    /// a draw whose vertex-side stages access UAVs ends the pass first; the pass's end re-arms them.
    hold_uav: bool,
    /// The pending barrier of a kept UAV barrier (hold_uav) goes into the open pass at its next draw.
    in_pass_due: bool,
    /// M4DX_PASS_KEEP: the pending render barrier is made only of transitions kept in the open pass
    /// (Interp::keep_ok); its next draw applies them (Sync::keep_in_pass). `keep_war`: one of them goes
    /// into UNORDERED_ACCESS (inpass_war after it).
    keep_due: bool,
    keep_war: bool,
    /// Resources that left UNORDERED_ACCESS in the open pass after draws that may have written UAVs.
    uav_out: Vec<u64>,
    /// Vertex-side waits (resource, 0 = any; stages) that a draw of the open pass took although they may be on the
    /// pass's own draws: due again when it ends.
    geo_again: Vec<(u64, MTLStages)>,
    /// A transition into UNORDERED_ACCESS of something the open pass's vertex shaders may have read went into the pass.
    geo_war: bool,
    /// Render stages (MTLRenderStages bits) the open render encoder has `Encoder::table` bound at, and
    /// whether the open compute encoder has it (M4DX_TABLE_DIET; reset when an encoder opens).
    tab_bound: usize,
    ctab_bound: bool,
    /// QueryOps wrote slot 0 of the same table behind `Encoder::tset`'s back.
    tab0_clobbered: bool,
    /// The last root-argument upload per kind (M4DX_BIND_DIET reuses it for the same bytes in the
    /// same command buffer; M4DX_STATS_CALLS counts such uploads).
    root_up: [RootUpload; 2],
    /// Render state set on the open render encoder (M4DX_STATE_DIET, M4DX_STATS_CALLS).
    rshadow: RenderShadow,
    /// The pipeline whose state the open compute encoder has set by encode_dispatch (None after any
    /// other compute pipeline state was set on it).
    cpso: Option<Arc<ComputePipeline>>,
    /// M4DX_ENC_FOLD: the open compute encoder is the ExecuteCommandLists barrier's (ecl_open).
    ecl_cenc: bool,
    /// M4DX_TS_INLINE: a timestamp went into the open ExecuteCommandLists encoder, which stayed open (stamp_inline).
    ecl_stamped: bool,
    /// M4DX_RT_COMPRESS_SELF: the compressed targets among `rts`, and the targets of the open pass that draw into their twins, with the
    /// command buffer for the copies back.
    self_targets: SelfTargets,
    redirected: Option<(Retained<ProtocolObject<dyn MTL4CommandBuffer>>, Vec<Redirect>)>,
    /// M4DX_TS_MERGE=pass: timestamps recorded while the render pass was open, written when it ends.
    held: Option<crate::timestamps::Held>,
    /// One of them came after the pass's last draw.
    stamped: bool,
}

/// `Encoder::self_reads`: the compressed targets that are bound, looked up once per set of targets.
#[derive(Default)]
struct SelfTargets {
    /// rtc::views_gen() when it was made; None: other targets were bound since.
    views: Option<u64>,
    /// Colour slots with a compressed texture.
    slots: u8,
    /// The view IDs that read what is bound, each with its slot's bit.
    ids: Vec<(u64, u8)>,
    /// The IDs the current draw may read (kept so that draws don't allocate).
    read: Vec<u64>,
}

/// A colour slot of a render pass that draws into its texture's twin (`Encoder::redirect`).
struct Redirect {
    slot: u8,
    tex: Arc<crate::device::Texture>,
    mip: u32,
    slice: u32,
    slices: u32,
}

/// Copies the redirected subresources texture -> twin, or `back`. Waits for everything before it, and everything after it
/// waits for it: also work in later lists and calls, which don't know of the copy (every stage on both sides, since
/// Metal doesn't pass a wait on through stages without work: research/lost_waits.md). False: no encoder.
fn twin_copies(cb: &ProtocolObject<dyn MTL4CommandBuffer>, sync: &mut Sync, parts: &[Redirect], back: bool) -> bool {
    let Some(enc) = new_cenc(cb, "twin") else {
        eprintln!("m4dx: M4DX_RT_COMPRESS_SELF: no encoder for the copy {}", if back { "back: a target keeps old contents" } else { "into the twin" });
        return false;
    };
    sync.internal(ProtocolObject::from_ref(&*enc));
    for r in parts {
        let Some(twin) = r.tex.rtc.as_deref().and_then(|r| r.twin_if_created()) else { continue };
        let main: &ProtocolObject<dyn MTLTexture> = &r.tex.mtl;
        let (src, dst) = if back { (twin, main) } else { (main, twin) };
        crate::passlog::ev(|| format!("rtc self {} {} {}/{}+{}", if back { "out" } else { "in" }, r.slot, r.mip, r.slice, r.slices));
        unsafe {
            enc.copyFromTexture_sourceSlice_sourceLevel_toTexture_destinationSlice_destinationLevel_sliceCount_levelCount(
                src, r.slice as _, r.mip as _, dst, r.slice as _, r.mip as _, r.slices as _, 1,
            );
        }
        crate::stats::count(crate::stats::RTC_COPIES, 1);
    }
    enc.barrierAfterStages_beforeQueueStages_visibilityOptions(MTLStages::All, MTLStages::All, MTL4VisibilityOptions::Device);
    enc.endEncoding();
    true
}

#[derive(Default)]
struct RootUpload {
    bytes: Vec<u8>,
    gpu: u64,
    retire: u64,
}

/// Render state set on the open render encoder (M4DX_STATE_DIET, M4DX_STATS_CALLS).
#[derive(Default)]
struct RenderShadow {
    /// M4DX_STATE_DIET: the last pipeline drawn with, held so `pso`/`dss` (addresses) stay its own.
    keep: Option<Arc<Pipeline>>,
    pso: usize,
    dss: usize,
    raster: Option<(usize, bool, usize)>,
    clip: Option<bool>,
    bias: Option<[u32; 3]>,
    blend: Option<[u32; 4]>,
    stencil: Option<(u32, u32)>,
    viewports: Vec<u8>,
    scissors: Vec<u8>,
    /// The encoder has the viewports and scissor rects of the last records (Encoder::set_views). False for a new or
    /// continued encoder and after either record.
    views: bool,
}

/// Records `v` in `last`; true if it was there already.
fn same_bytes<T: Copy>(last: &mut Vec<u8>, v: &[T]) -> bool {
    let b = unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, std::mem::size_of_val(v)) };
    if last.as_slice() == b {
        return true;
    }
    last.clear();
    last.extend_from_slice(b);
    false
}

/// A render pass left open at the end of a list for the next list of the same ExecuteCommandLists call
/// (same command buffer) to continue: HZD records its G-buffer across 14-21 lists of one call, with only
/// a UAV barrier between them.
pub(crate) struct Carry {
    enc: Retained<ProtocolObject<dyn MTL4RenderCommandEncoder>>,
    rts: wire::m4dx_cmd_set_render_targets,
    rt_size: (u32, u32),
    pass_mask: u16,
    /// The list's Sync: its producer barrier is issued when the pass finally ends.
    sync: Sync,
    uav: bool,
    geo_uav: bool,
    geo_access: bool,
    uav_any: bool,
    war: Option<(MTLStages, MTLStages)>,
    hold_uav: bool,
    /// Interp::keep_due / keep_war: kept transitions still pending (applied when the next list continues
    /// the pass, adopt_carry).
    keep_due: bool,
    keep_war: bool,
    /// M4DX_PASS_WAR: a barrier of a later list, into UNORDERED_ACCESS, is pending: the first draw that may write UAVs ends the pass.
    war_due: bool,
    geo_war: bool,
    uav_out: Vec<u64>,
    geo_again: Vec<(u64, MTLStages)>,
    draws: u32,
    /// Interp::dstore.
    dstore: Vec<crate::discard::PendingStore>,
    /// Interp::held.
    held: Option<crate::timestamps::Held>,
    /// Interp::stamped.
    stamped: bool,
}

impl Carry {
    /// Ends the pass as the list that opened it would have, at `pos` of `scan` (discard store actions).
    fn end(mut self, scan: &crate::discard::Scan, pos: u32, undef: &mut crate::discard::Undef) {
        crate::stats::pass_end(crate::stats::PASS_END_LIST);
        crate::passlog::ev(|| format!("r {} {}", self.draws, crate::stats::pass_end_name(crate::stats::PASS_END_LIST)));
        if let Some(h) = self.held.take() {
            h.write(&self.enc, self.draws);
        }
        resolve_stores(&self.enc, std::mem::take(&mut self.dstore), scan, pos, undef);
        self.sync.end(ProtocolObject::from_ref(&*self.enc), Sync::RENDER);
        self.enc.endEncoding();
    }
}

/// Sets the store actions a render pass deferred (MTLStoreActionUnknown, `discard::PendingStore`)
/// as it ends at `pos`: DontCare when a discard makes the contents undefined before anything may
/// read them, Store otherwise.
fn resolve_stores(
    enc: &ProtocolObject<dyn MTL4RenderCommandEncoder>,
    dstore: Vec<crate::discard::PendingStore>,
    scan: &crate::discard::Scan,
    pos: u32,
    undef: &mut crate::discard::Undef,
) {
    for p in dstore {
        let why = p.decide(scan, pos);
        let a = if why != 0 { MTLStoreAction::DontCare } else { MTLStoreAction::Store };
        match p.slot {
            crate::discard::SLOT_DEPTH => enc.setDepthStoreAction(a),
            crate::discard::SLOT_STENCIL => enc.setStencilStoreAction(a),
            i => unsafe { enc.setColorStoreAction_atIndex(a, i as _) },
        }
        if why != 0 {
            crate::stats::count(crate::stats::DONTCARE_STORE, 1);
            crate::passlog::ev(|| format!("O {} {:x} {why}", match p.slot { crate::discard::SLOT_DEPTH => "d".to_string(), crate::discard::SLOT_STENCIL => "s".to_string(), i => format!("c{i}") }, p.tex));
        }
        // Discarded after the pass's last draw: a later pass needn't load it either.
        if why == 1 {
            undef.mark(&p);
        }
    }
}

/// Whether this is the first ExecuteIndirect of the pipeline with these shaders that may lose draws (logged once each).
fn first_drop(hashes: [u64; 2]) -> bool {
    static SEEN: Mutex<std::collections::BTreeSet<[u64; 2]>> = Mutex::new(std::collections::BTreeSet::new());
    SEEN.lock().unwrap_or_else(|e| e.into_inner()).insert(hashes)
}

/// Bytes of a top-level argument buffer an ExecuteIndirect patch (source word, destination word, words) sets.
fn patched((_, dst, words): (u32, u32, u32)) -> std::ops::Range<usize> {
    dst as usize * 4..(dst + words) as usize * 4
}

/// Root arguments `data` with the parts one ExecuteIndirect command sets, from its copy `args`.
fn patch_root(data: &mut [u8], args: &[u8], patches: &[(u32, u32, u32)]) {
    for r in patches.iter().map(|p| patched(*p)) {
        data[r.clone()].copy_from_slice(&args[r]);
    }
}

fn zero_root(data: &mut [u8], patches: &[(u32, u32, u32)]) {
    for p in patches {
        data[patched(*p)].fill(0);
    }
}

/// A root signature and the CPU copy of its top-level argument buffer.
#[derive(Default)]
struct RootState {
    sig: Option<Arc<RootSig>>,
    data: Vec<u8>,
}

impl RootState {
    fn write(&mut self, index: u32, offset: u32, bytes: &[u8]) {
        let Some(sig) = &self.sig else { return };
        let Some(&base) = sig.offsets.get(index as usize) else { return };
        let at = (base + offset) as usize;
        if let Some(dst) = self.data.get_mut(at..at + bytes.len()) {
            dst.copy_from_slice(bytes);
        }
    }
}

impl Interp {
    /// The only writers of `viewports` and `scissors`: the next draw sets both again (RenderShadow::views), as the
    /// scissor rects are cut to the viewports.
    fn record_viewports(&mut self, c: wire::m4dx_cmd_set_viewports) {
        self.viewports = Some(c);
        self.rshadow.views = false;
    }

    fn record_scissors(&mut self, c: wire::m4dx_cmd_set_scissors) {
        self.scissors = Some(c);
        self.rshadow.views = false;
    }

    /// Sync::in_pass's `split` for the open pass (M4DX_INPASS_SPLIT): a draw of it may have written UAVs.
    fn inpass_split(&self) -> bool {
        inpass_split() && self.pass_uav
    }

    /// After Sync::in_pass kept a barrier in the open pass: counts (M4DX_STATS `inpass_uav`) and logs
    /// (M4DX_PASSLOG `j <site> <writes> <any access> <geo access> <draws>`) one that orders render stages
    /// after render stages while a draw of the pass may access UAVs. Sites: `b` at the barrier, `d` at the
    /// next draw (hold_uav). With M4DX_INPASS_SPLIT the draws before it only read UAVs (it would have
    /// ended the pass otherwise): the first later draw of the pass that may write UAVs ends it
    /// (`inpass_war`, prepare_draw).
    fn inpass_kept(&mut self, site: &'static str) {
        if self.sync.inpass_rr && self.pass_uav_any {
            crate::stats::count(crate::stats::INPASS_UAV, 1);
            crate::passlog::ev(|| format!("j {site} {} {} {} {}", self.pass_uav as u8, self.pass_uav_any as u8, self.pass_geo_access as u8, self.pl_draws));
            if inpass_split() {
                self.inpass_war = Some(war_or(self.inpass_war, self.sync.inpass_last));
            }
        }
    }

    /// M4DX_PASS_KEEP: the transition `c`, recorded with a render pass open, orders nothing between draws
    /// of that pass, so a queue barrier inside it (Sync::keep_in_pass) is all it needs: it orders the
    /// pass's later draws against earlier encoders (bench/ovbarrier.m: Fragment -> Vertex that way is
    /// honoured, as for Sync::draw), and the pass's producer barrier passes it on to later work.
    /// Sync::in_pass would end the pass for a Fragment -> vertex-side wait, because Metal doesn't honour
    /// that between draws of one encoder (bench/fvbarrier.m); here no earlier draw of the pass can be on
    /// the 'after' side:
    /// - a resource transition (not UAV/aliasing), not of the pass's attachments (whose earlier draws wrote
    ///   them), states not COMMON (anything) nor STREAM_OUT (draws of the pass may write it);
    /// - into UNORDERED_ACCESS: later draws of the pass could write what earlier ones read, so the first
    ///   later draw that may write UAVs ends the pass (inpass_war, as for M4DX_INPASS_SPLIT);
    /// - out of UNORDERED_ACCESS only when no draw of the pass may have written UAVs (Pipeline::writes_uavs):
    ///   otherwise an earlier draw may have written the resource. Out of the other write states (render
    ///   target / depth of another pass, copy / resolve destination) the writer is an earlier encoder;
    ///   read states on both sides need no order between the pass's draws at all, unless the resource left
    ///   UNORDERED_ACCESS inside this pass, whose draws may have written it (`uav_out`).
    /// - nothing else pending for render work but other kept transitions (`keep_due`), no UAV barrier
    ///   waiting for the next draw (in_pass_due), and the default barrier modes.
    fn keep_ok(&self, c: &wire::m4dx_cmd_barrier) -> bool {
        c.texture != 0
            && keep_states(c.state_before, c.state_after, self.pass_uav)
            && !self.uav_out.contains(&c.texture)
            && !self.rts.as_ref().is_some_and(|r| binds(r, c.texture))
            && !self.in_pass_due
            && (self.keep_due || (self.sync.view(1).is_none() && self.sync.geo_recent.is_empty()))
            && barrier_mode() == 0
            && !Sync::full()
            && !list_sync_full()
    }

    /// A draw's pipeline-statistics counts, when a query is active (see `pstats`).
    fn pstats_draw(&mut self, count: u32, instances: u32) {
        if self.pstats.is_empty() {
            return;
        }
        let (v, p) = (count as u64 * instances as u64, pstats_prims(self.topology, count) as u64 * instances as u64);
        let emu = self.pipeline.as_ref().and_then(|p| p.emu);
        let q = &mut self.pstats_cpu;
        q[0] += v; // IAVertices
        q[1] += p; // IAPrimitives
        q[2] += v; // VSInvocations
        match emu {
            Some(crate::pipeline::Emu::Geometry(_)) => q[3] += p, // GSInvocations
            Some(crate::pipeline::Emu::Tessellation(_)) => q[8] += p, // HSInvocations (patches)
            None => {}
        }
        q[5] += p; // CInvocations
        q[6] += p; // CPrimitives
    }

    /// pstats_indirect's flags for the bound graphics pipeline.
    fn pstats_flags(&self) -> u32 {
        match self.pipeline.as_ref().and_then(|p| p.emu) {
            Some(crate::pipeline::Emu::Geometry(_)) => 1,
            Some(crate::pipeline::Emu::Tessellation(_)) => 2,
            None => 0,
        }
    }

    fn prim(&self) -> MTLPrimitiveType {
        match self.topology {
            1 => MTLPrimitiveType::Point,
            2 => MTLPrimitiveType::Line,
            3 => MTLPrimitiveType::LineStrip,
            5 => MTLPrimitiveType::TriangleStrip,
            _ => MTLPrimitiveType::Triangle,
        }
    }

    fn end_encoder(&mut self) {
        self.end_render();
        self.end_compute();
    }

    /// Ends the previous list's carried render pass; what its list's barriers left pending (Sync::tail)
    /// now orders this list's work.
    fn end_carry(&mut self) {
        if let Some(mut k) = self.carry.take() {
            let again = std::mem::take(&mut k.geo_again);
            let tail = k.sync.tail();
            k.end(&self.scan, self.pos, &mut self.undef);
            self.sync.unmet_pass_ended();
            self.sync.inherit(tail);
            self.sync.geo_due(again);
        }
    }

    /// The open render pass may stay open for the next list (Carry): no pending clears, occlusion or
    /// visibility state, attachments from render targets, and the default barrier modes.
    fn can_carry(&self) -> bool {
        self.carry_block().is_none()
    }

    /// Why the open render pass can't stay open for the next list (can_carry; M4DX_PASSLOG `kn <why>`).
    fn carry_block(&self) -> Option<&'static str> {
        static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *OFF.get_or_init(|| std::env::var("M4DX_PASS_CARRY").is_ok_and(|v| v == "0")) {
            return Some("off");
        }
        let has_att = self.pass_mask & 0xff != 0 || self.rts.as_ref().is_some_and(|r| r.has_depth & 1 != 0);
        let why = [
            (self.enc.is_none(), "enc"),
            (self.cenc.is_some(), "cenc"),
            (self.in_pass_due, "due"),
            (!has_att, "att"),
            (!self.pending_clears.is_empty(), "clears"),
            (self.qops.is_some(), "qops"),
            (self.pass_vis, "vis"),
            (self.visibility.is_some(), "visibility"),
            (self.occlusion_seen, "occlusion"),
            (self.redirected.is_some(), "twin"),
            (list_sync_full() || barrier_mode() > 1, "mode"),
        ];
        why.iter().find(|w| w.0).map(|w| w.1)
    }

    fn end_render(&mut self) {
        self.rebound = false;
        self.in_pass_due = false;
        self.keep_due = false;
        self.keep_war = false;
        self.geo_war = false;
        self.uav_out.clear();
        if std::mem::take(&mut self.hold_uav) {
            self.sync.geo_wait |= state_stages(0x8);
        }
        if let Some(e) = self.enc.take() {
            crate::stats::pass_end(self.op);
            crate::passlog::ev(|| format!("r {} {}", self.pl_draws, crate::stats::pass_end_name(self.op)));
            let t = crate::stats::ops_enabled().then(std::time::Instant::now);
            if let Some(h) = self.held.take() {
                h.write(&e, self.pl_draws);
            }
            if !self.dstore.is_empty() {
                resolve_stores(&e, std::mem::take(&mut self.dstore), &self.scan, self.pos, &mut self.undef);
            }
            self.sync.rt_fence(self.pl_draws);
            self.sync.end_handing(ProtocolObject::from_ref(&*e), Sync::RENDER);
            e.endEncoding();
            self.pass_vis = false;
            // Occlusion work recorded inside the pass: one kernel, right after it (nothing after a lone EndQuery).
            if let Some(q) = self.qops.take().filter(|q| q.len() > 0) {
                if let Some(enc) = new_cenc(&q.cb, "qops") {
                    let threads = q.finish() as usize;
                    self.sync.internal(ProtocolObject::from_ref(&*enc));
                    enc.setComputePipelineState(&q.pso);
                    unsafe { q.table.setAddress_atIndex(q.gpu, 0) };
                    self.tab0_clobbered = true;
                    enc.setArgumentTable(Some(&q.table));
                    enc.dispatchThreads_threadsPerThreadgroup(MTLSize { width: threads, height: 1, depth: 1 }, MTLSize { width: threads.min(64), height: 1, depth: 1 });
                    enc.endEncoding();
                }
            }
            // M4DX_RT_COMPRESS_SELF: the pass drew into twins: back into the targets before anything else runs.
            if let Some((cb, parts)) = self.redirected.take() {
                twin_copies(&cb, &mut self.sync, &parts, true);
            }
            if let Some(t) = t {
                crate::stats::op_time(crate::stats::OP_ENCODER_END, t.elapsed().as_nanos() as u64);
            }
        }
        self.sync.geo_due(std::mem::take(&mut self.geo_again));
    }

    /// The next zeroed segment slot of the region, if it has one left: (buffer, offset, GPU address).
    fn vis_slot(&mut self) -> Option<(Retained<ProtocolObject<dyn MTLBuffer>>, u64, u64)> {
        let (b, off, gpu, used) = self.vis_region.as_mut()?;
        if *used >= vis_slots() {
            return None;
        }
        let r = (b.clone(), *off + *used * 8, *gpu + *used * 8);
        *used += 1;
        Some(r)
    }

    /// After a split: the counters that live as long as the list (occlusion segments, SO statistics) stay in
    /// upload memory of the command buffer before.
    fn hold_counters(&self, up: &mut UploadRing, retire: u64) {
        if let Some((_, _, gpu, _)) = &self.vis_region {
            up.hold(*gpu, retire);
        }
        if self.so_stats.is_some() {
            up.hold(self.so_stats_gpu, retire);
        }
    }

    fn vis_free(&self) -> u64 {
        self.vis_region.as_ref().map_or(0, |r| vis_slots() - r.3)
    }

    /// M4DX_ENC_FOLD: work about to continue the open compute encoder saves an encoder of its own. The first
    /// work in the ExecuteCommandLists barrier's encoder is counted when it ends (end_compute).
    fn folds_into(&self) -> bool {
        self.cenc.is_some() && !(self.ecl_cenc && self.pl_cops == 0)
    }

    fn end_compute(&mut self) {
        self.ecl_stamped = false;
        let ecl = std::mem::take(&mut self.ecl_cenc);
        if ecl && self.pl_cops > 0 {
            fold_noted("ecl");
        }
        if let Some(e) = self.cenc.take() {
            if ecl && ecl_wide() {
                e.barrierAfterStages_beforeQueueStages_visibilityOptions(MTLStages::All, MTLStages::All, MTL4VisibilityOptions::Device);
            }
            crate::passlog::ev(|| format!("c {} {}", self.pl_cops, crate::stats::pass_end_name(self.op)));
            let t = crate::stats::ops_enabled().then(std::time::Instant::now);
            self.sync.end(ProtocolObject::from_ref(&*e), Sync::COMPUTE);
            e.endEncoding();
            if let Some(t) = t {
                crate::stats::op_time(crate::stats::OP_ENCODER_END, t.elapsed().as_nanos() as u64);
            }
        }
    }
}

/// SET_VERTEX_BUFFERS: copies the views the record sets into the slots, not all 32 it has room for. D3D12: size 0 is a
/// null view, its address is ignored.
fn set_vertex_buffers(vbs: &mut [wire::m4dx_vertex_buffer_view; 32], rec: &[u8]) -> Result<(), &'static str> {
    type C = wire::m4dx_cmd_set_vertex_buffers;
    if rec.len() < size_of::<C>() {
        return Err("short command record");
    }
    let c = rec.as_ptr() as *const C;
    let (start, count) = unsafe { (std::ptr::read_unaligned(&raw const (*c).start) as usize, std::ptr::read_unaligned(&raw const (*c).count).min(32) as usize) };
    for i in 0..count.min(vbs.len().saturating_sub(start)) {
        let mut vb = unsafe { std::ptr::read_unaligned((&raw const (*c).vb).cast::<wire::m4dx_vertex_buffer_view>().add(i)) };
        if vb.size == 0 {
            vb.gpu_va = 0;
        }
        vbs[start + i] = vb;
    }
    Ok(())
}

fn read<T: Copy>(rec: &[u8]) -> Result<T, &'static str> {
    if rec.len() < size_of::<T>() {
        return Err("short command record");
    }
    Ok(unsafe { std::ptr::read_unaligned(rec.as_ptr() as *const T) })
}

/// Before GPU work that writes bytes [va, va + len) in `cb`: if a ResolveQueryData copy deferred to
/// `cb`'s end (timestamps.rs) targets that range, run it (and the pending resolves) now, so the
/// later write lands last, as recorded.
fn flush_deferred_overlap(cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp, va: u64, len: u64) -> Result<(), &'static str> {
    // M4DX_TS_MODE=cpu: the CPU must not write over it later either.
    crate::timestamps::supersede(va, len);
    if crate::timestamps::deferred_copy_overlaps(cb, va, len) {
        it.end_encoder();
        crate::timestamps::flush(cb)?;
        it.sync.need_int(MTLStages::Blit, MTLStages::All);
    }
    Ok(())
}

/// Query timestamps: nanoseconds on a monotonic clock (encode time; GPU timestamps come later).
fn timestamp_ns() -> u64 {
    static BASE: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    BASE.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64
}

/// Metal asserts on out-of-range copies; D3D12 calls them undefined. Skip them instead.
fn sub_ok(t: &crate::device::Texture, mip: u32, slice: u32) -> bool {
    mip < t.mips && slice < t.mtl.arrayLength() as u32
}

/// Selects an RTV's layer on a colour attachment: an array slice, or a depth plane of a 3D texture.
fn set_layer(att: &MTLRenderPassColorAttachmentDescriptor, t: &crate::device::Texture, layer: u32) {
    if t.ty == MTLTextureType::Type3D {
        att.setDepthPlane(layer as _);
    } else {
        att.setSlice(layer as _);
    }
}

/// Commands SetPredication applies to (D3D12: draws, dispatches, ExecuteIndirect, clears, copies, resolves).
fn predicated(op: u32) -> bool {
    matches!(
        op,
        wire::M4DX_OP_DRAW
            | wire::M4DX_OP_DRAW_INDEXED
            | wire::M4DX_OP_DISPATCH
            | wire::M4DX_OP_EXECUTE_INDIRECT
            | wire::M4DX_OP_CLEAR_RTV
            | wire::M4DX_OP_CLEAR_DSV
            | wire::M4DX_OP_CLEAR_UAV
            | wire::M4DX_OP_COPY_BUFFER
            | wire::M4DX_OP_COPY_BUFFER_TO_TEXTURE
            | wire::M4DX_OP_COPY_TEXTURE_TO_BUFFER
            | wire::M4DX_OP_COPY_TEXTURE
            | wire::M4DX_OP_RESOLVE
            | wire::M4DX_OP_UPSCALE
    )
}

/// Like sub_ok, for render-target layers (3D textures have one per depth plane of the mip).
fn rt_ok(t: &crate::device::Texture, mip: u32, layer: u32) -> bool {
    if t.ty == MTLTextureType::Type3D { mip < t.mips && layer < (t.depth >> mip).max(1) } else { sub_ok(t, mip, layer) }
}

/// Reads a record that may be shorter than `T` (variable-length tail); the rest is zero.
fn read_partial<T: Copy + Default>(rec: &[u8]) -> T {
    let mut v = T::default();
    let n = rec.len().min(size_of::<T>());
    unsafe { std::ptr::copy_nonoverlapping(rec.as_ptr(), &mut v as *mut T as *mut u8, n) };
    v
}

/// Synchronisation between the encoders of one command list (P5, step 1).
///
/// MTL4 tracks no hazards, and every encoder used to start with an All→All barrier with device
/// visibility. Now an encoder of application work waits only when something requires it:
/// - D3D12 ResourceBarriers recorded since the last barrier, with stages from the transition's
///   states (UAV, aliasing and COMMON: everything);
/// - the first encoder of a command list (D3D12 orders ExecuteCommandLists calls);
/// - a render pass whose attachments an earlier, unsynchronised pass wrote: D3D12 orders render
///   target and depth writes without barriers;
/// - M4DX's own multi-pass work (ExecuteIndirect kernels, so_update, queries, predication), and
///   copies, UAV clears and resolves, wait for everything before them, and everything after them
///   waits for them.
/// So the barriers saved are those between dispatches and between render passes.
/// The state lives in the list's Interp, so it holds for encoding at Close time as well.
/// `M4DX_BARRIERS=always` restores the old barrier before every encoder.
struct Sync {
    /// The last in_pass applied a barrier ordering render stages after render stages (M4DX_PASSLOG
    /// and M4DX_STATS only).
    inpass_rr: bool,
    /// Its (after, before) stages (render part of before).
    inpass_last: (MTLStages, MTLStages),
    /// (after, before) stages of the barrier the next encoders need, by the kind of encoder that takes
    /// them (Sync::kind: compute, render). Without M4DX_PRODUCER_NARROW in a tailed list the two act as
    /// one barrier (Sync::view: their union), as before the split.
    pending: [Option<(MTLStages, MTLStages)>; 2],
    /// Queue stages of later work that must wait for the open app encoder to finish: a producer
    /// barrier issued when it ends. Metal's consumer barriers order only their own encoder, so the
    /// encoder that waited for a D3D12 barrier passes the ordering on to everything after it.
    producer: MTLStages,
    /// Attachments (texture handles) render passes wrote since the last barrier covering fragment work.
    attachments: Vec<u64>,
    /// Narrow barrier stages (default; M4DX_BARRIER_STAGES=full turns them off): the 'after' stages
    /// of deferred geometry-stage waits. A barrier to a shader-resource or UAV state only needs the
    /// vertex-side stages to wait if a draw's vertex-side shaders access SRVs or UAVs
    /// (Pipeline::geo_reads). Those draws take the wait (a queue barrier before the draw, `draw`);
    /// other render passes keep only the fragment wait, so their vertex work can overlap the fragment
    /// work of the pass before. It stays until a draw takes it (that encoder's end then carries it on
    /// to later vertex-side work) or a full barrier covers it.
    geo_wait: MTLStages,
    /// M4DX_RR_NARROW (queue mode with M4DX_LIST_CARRY; `rr`): deferred geometry waits of transitions,
    /// by resource: (resource handle, 'after' stages). Only draws whose vertex-side stages may read
    /// the resource (uavres, `Sync::draw`) take them; `geo_wait` keeps the rest (UAV barriers, the
    /// list start, held UAV barriers). At most RR_MAX entries; more go into `geo_wait`.
    geo_res: Vec<(u64, MTLStages)>,
    /// M4DX_RR_NARROW applies to this list (set by encode_stream_carry).
    rr: bool,
    /// M4DX_RR_NARROW: a draw was encoded in the open render encoder after its last queue barrier
    /// that made vertex-side stages wait (so those stages did wait: `end`).
    geo_drawn: bool,
    /// M4DX_ONE_PRODUCER: the encoder that ends now may leave its second producer barrier to the next ones (`end_handing`).
    hand_over: bool,
    /// Deferred geometry waits recorded since the open render pass began (in_pass folds them back).
    geo_recent: MTLStages,
    /// Some of geo_recent came from a barrier other than a UAV barrier.
    recent_other: bool,
    /// The open render encoder took deferred geometry waits: it ends with a producer barrier from its
    /// vertex-side stages to later vertex-side stages, which then carries them.
    geo_pass: bool,
    /// M4DX_UAV_TRACK: shader stages that may have accessed UAVs (read or write) since the last UAV
    /// barrier or full barrier of this list; all shader stages at the list start (earlier lists of the
    /// call are unknown). A UAV barrier, and a transition out of UNORDERED_ACCESS to a shader-read
    /// state, wait only for these stages: a dispatch after render passes that bind no UAVs no longer
    /// waits for their vertex and fragment work. Empty when the flag is off.
    uav_access: MTLStages,
    /// Narrow: a UAV barrier deferred the geometry wait for earlier UAV accesses (to draws whose
    /// vertex-side shaders access SRVs/UAVs) and no full barrier came since: vertex fetch, index fetch,
    /// constant reads and indirect arguments may not be ordered after them (Sync::uav_track_masks).
    /// True at the list start unless a SyncTail says otherwise.
    uav_geo_deferred: bool,
    /// The list was encoded in order on the queue thread and handed the previous list's state
    /// (adopt_tail, M4DX_LIST_CARRY / _COPY_NARROW / _PRODUCER_NARROW): pending barriers survive to
    /// the next list, so the narrowed rules that depend on that may apply.
    tailed: bool,
    /// The part of `pending` that D3D12 asks for (barriers, render-target order, the list-start rule),
    /// stages taken away as encoders take them like `pending`'s: what a SyncTail hands on. M4DX's own
    /// waits (copies, internal passes: `int_before`) end with the list as before; the encoder that took
    /// part of them still passes them on to both kinds (producer_scope).
    app: [Option<(MTLStages, MTLStages)>; 2],
    /// 'Before' stages of `pending` that M4DX's own work asked for (Sync::internal, need_int).
    int_before: MTLStages,
    /// M4DX_COPY_NARROW: the last D3D12 state each resource was transitioned to in this call.
    states: Vec<(u64, u32)>,
    /// (after, before) stages of the D3D12 barriers recorded since the pending barrier was last taken
    /// in full. What of them is still pending at the end of the list (`tail`) must order the next
    /// lists: the end of encode_stream_carry issues it (encode_tail_barrier), or a carried render pass
    /// hands it to the next list.
    recorded: Option<(MTLStages, MTLStages)>,
    /// M4DX_COPY_TAIL: the state before M4DX's own wait on everything (`pending_all`), while no encoder has taken it.
    held: Option<Box<HeldTail>>,
    /// Transitions whose waits the resource's next transition may have to repeat (Unmet).
    unmet: Vec<Unmet>,
    /// The barrier being recorded is of one subresource: what `unmet` holds for the resource stays, for the others.
    partial: bool,
    /// M4DX_DISPATCH_OVERLAP=1: what the dispatches of the open compute encoder access.
    dov: DispatchDeps,
    /// M4DX_RR_NARROW: `draw`'s buffer for a draw's resources, kept so draws don't allocate.
    rr_keys: Vec<u64>,
    /// M4DX_BARRIER_RELAX=q: the open compute encoder (its address) and, for its Dispatch and Blit stages, the
    /// stages of earlier encoders its queue barriers so far made them wait for (Sync::qbar).
    qcov: Option<(usize, [MTLStages; 2])>,
    /// M4DX_BARRIER_RELAX=c: the copies encoded in the open compute encoder (its address) since its last encoder
    /// barrier or its start, when nothing else was (Sync::transfer_continue).
    crun: Option<(usize, Vec<CopyAccess>)>,
    /// M4DX_BARRIER_RELAX=f: the open render pass began with a queue barrier ordering its fragment work after all
    /// earlier fragment work: its attachments (Sync::rt_fence).
    rtf: Option<Vec<u64>>,
}

/// Barriers on one resource order everything before the first of them against everything after the last. A transition
/// S1 -> S2 is encoded as a wait of S2's stages for S1's, so a chain S1 -> S2 -> S3 orders S1's stages before S3's only
/// if some work at S2's stages waited in between. When none did (RENDER_TARGET -> NON_PIXEL -> PIXEL_SHADER_RESOURCE
/// with no dispatch between: the pass sampling the texture waited for vertex and compute work only), S2 -> S3 has to
/// wait for S1's stages too. The same for a transition M4DX_READ_NOOP left out (COPY_SOURCE -> PIXEL_SHADER_RESOURCE ->
/// RENDER_TARGET: the pass must wait for the copy). Kept only while it says more than the state's own stages.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Unmet {
    /// 0: the last UAV barrier.
    resource: u64,
    /// What the transition waits for.
    after: MTLStages,
    /// The stages it made wait at once, and those of them that an encoder has taken since.
    before: MTLStages,
    taken: MTLStages,
    /// The same for the open render pass: its own work can't pass the wait on to its later draws' vertex work
    /// (which runs first), so transitions recorded inside it repeat the wait.
    here: MTLStages,
    /// Stages that may have read the resource before a transition that was left out.
    readers: MTLStages,
}

/// The resources one dispatch may access and write (crate::uavres keys: unix handles, ANY = unknown).
pub(crate) struct DispatchAccess {
    acc: Vec<u64>,
    wr: Vec<u64>,
}

impl DispatchAccess {
    fn any() -> DispatchAccess {
        DispatchAccess { acc: vec![crate::uavres::ANY], wr: vec![crate::uavres::ANY] }
    }
}

/// M4DX_DISPATCH_OVERLAP=1: dispatch-level ordering inside one compute encoder. D3D12 orders
/// dispatches only through barriers; a barrier between dispatches of one Metal encoder becomes an
/// encoder barrier (Dispatch|Blit -> Dispatch) that waits for *every* earlier dispatch of the encoder,
/// so a chain of small dispatches with a UAV barrier between each pair runs one at a time
/// (bench/dispatchbench.m). HZD records a NULL UAV barrier between most consecutive dispatches, and
/// many of those order dispatches that share no resource (research/dispatch_overlap.md).
/// With the flag, the encoder barrier for a D3D12 barrier recorded between dispatches is issued lazily:
/// only before the first later dispatch that may touch a resource an earlier dispatch of the encoder
/// (since the last encoder barrier) wrote, or write one they accessed, or when anything is unknown
/// (heap indexing, DXBC, ExecuteIndirect, copies, M4DX's own waits, aliasing/COMMON barriers, a
/// transition of a resource those dispatches accessed). The queue barrier part (Sync::emit) is
/// unchanged, so work in other encoders is ordered as before; the encoder's producer barrier covers
/// all its dispatches.
#[derive(Default)]
struct DispatchDeps {
    /// Accessed / written by the dispatches since the encoder's last encoder barrier (its start).
    seg_acc: Vec<u64>,
    seg_wr: Vec<u64>,
    /// A D3D12 barrier between dispatches of the open encoder was deferred: the dispatches before it
    /// (accessed / written) still need ordering against later dispatches that touch the same resources.
    pre: bool,
    pre_acc: Vec<u64>,
    pre_wr: Vec<u64>,
    /// Resources transitioned by the deferred barriers: a later dispatch that accesses one waits.
    pre_trans: Vec<u64>,
    /// Barriers recorded since the last dispatch: resources transitioned between UAV/SRV states (which
    /// a dispatch can access only through the bindings DispatchAccess tracks), and any other barrier
    /// (aliasing, a transition from or to another state).
    trans: Vec<u64>,
    other: bool,
}

impl DispatchDeps {
    /// Nothing before in the encoder needs ordering (a new encoder, or an encoder barrier was issued).
    fn reset(&mut self) {
        self.seg_acc.clear();
        self.seg_wr.clear();
        self.pre = false;
        self.pre_acc.clear();
        self.pre_wr.clear();
        self.pre_trans.clear();
        self.trans.clear();
        self.other = false;
    }

    /// Work whose accesses aren't tracked (a copy, M4DX's own pass) is in the encoder: any later
    /// deferral sees an unknown access.
    fn unknown(&mut self) {
        self.reset();
        self.seg_acc.push(crate::uavres::ANY);
        self.seg_wr.push(crate::uavres::ANY);
    }

    fn add(&mut self, a: &DispatchAccess) {
        for k in &a.acc {
            if !self.seg_acc.contains(k) {
                self.seg_acc.push(*k);
            }
        }
        for k in &a.wr {
            if !self.seg_wr.contains(k) {
                self.seg_wr.push(*k);
            }
        }
    }

    /// The dispatch `a` may conflict with the dispatches before the deferred barrier.
    fn conflict(&self, a: &DispatchAccess) -> bool {
        use crate::uavres::ANY;
        self.pre_acc.contains(&ANY)
            || a.acc.contains(&ANY)
            || a.wr.iter().any(|k| self.pre_acc.contains(k))
            || a.acc.iter().any(|k| self.pre_wr.contains(k) || self.pre_trans.contains(k))
    }

    /// The barriers recorded since the last dispatch can wait for the dispatches that may conflict:
    /// UAV barriers, and transitions between UAV and SRV states (a later dispatch that accesses the
    /// resource waits, `pre_trans`).
    fn deferrable(&self) -> bool {
        !self.other
    }
}

/// M4DX_COPY_TAIL: what `Sync::pending_all` replaces with M4DX's own wait on everything. That wait ends with the
/// list; if no encoder took it by then, this state goes on to the next lists instead (Sync::take_tail, tail).
/// Until then the list's barriers are applied to both (Sync::barrier), so this is the state the list would have
/// without the copies.
struct HeldTail {
    pending: [Option<(MTLStages, MTLStages)>; 2],
    app: [Option<(MTLStages, MTLStages)>; 2],
    recorded: Option<(MTLStages, MTLStages)>,
    attachments: Vec<u64>,
    geo_wait: MTLStages,
    geo_res: Vec<(u64, MTLStages)>,
    geo_recent: MTLStages,
    recent_other: bool,
    uav_access: MTLStages,
    uav_geo_deferred: bool,
    unmet: Vec<Unmet>,
}

/// The barrier state a list ends with, for the next list of the same ExecuteCommandLists call when
/// the lists are encoded in order (M4DX_ENCODE_ASYNC=queue). The first list of a call starts from an
/// empty one: the call's leading barrier (Queue::ecl_barrier) made it wait for everything, or the queue
/// was idle.
#[derive(Clone, PartialEq)]
pub(crate) struct SyncTail {
    pending: [Option<(MTLStages, MTLStages)>; 2],
    attachments: Vec<u64>,
    geo_wait: MTLStages,
    geo_res: Vec<(u64, MTLStages)>,
    uav_access: MTLStages,
    uav_geo_deferred: bool,
    states: Vec<(u64, u32)>,
    unmet: Vec<Unmet>,
    /// The list had no work and handed the pass before it on: `geo_recent`, `recent_other` for adopt_carry.
    recent: (MTLStages, bool),
}

impl Default for SyncTail {
    fn default() -> SyncTail {
        SyncTail { pending: [None, None], attachments: Vec::new(), geo_wait: MTLStages::empty(), geo_res: Vec::new(), uav_access: MTLStages::empty(), uav_geo_deferred: false, states: Vec::new(), unmet: Vec::new(), recent: (MTLStages::empty(), false) }
    }
}

impl Default for Sync {
    fn default() -> Sync {
        // A list doesn't wait for all earlier work: Queue::submit puts a barrier in front of each
        // ExecuteCommandLists call (ecl_barrier), and the lists of one call get no implicit barrier in
        // D3D12. Render-target and depth writes stay ordered across lists, so the first render pass
        // still waits for earlier fragment work. M4DX_LIST_SYNC=1: every list waits for everything.
        let start = if list_sync_full() || barrier_mode() == 2 { (MTLStages::All, MTLStages::All) } else { (MTLStages::Fragment, MTLStages::Fragment) };
        // Narrow: earlier lists of the same ExecuteCommandLists call may have left geometry waits
        // deferred, and their producer barriers don't carry them: the first draws that need one wait
        // for everything.
        let geo_wait = if narrow_stages() { MTLStages::All } else { MTLStages::empty() };
        let uav_access = if uav_track() { Sync::SHADERS } else { MTLStages::empty() };
        let start = Sync::slots(start.0, start.1);
        Sync { inpass_rr: false, hand_over: false, inpass_last: (MTLStages::empty(), MTLStages::empty()), pending: start, producer: MTLStages::empty(), attachments: Vec::new(), geo_wait, geo_res: Vec::new(), rr: false, geo_drawn: false, geo_recent: MTLStages::empty(), recent_other: false, geo_pass: false, uav_access, uav_geo_deferred: true, tailed: false, app: start, int_before: MTLStages::empty(), states: Vec::new(), recorded: None, held: None, unmet: Vec::new(), partial: false, dov: DispatchDeps::default(), rr_keys: Vec::new(), qcov: None, crun: None, rtf: None }
    }
}

impl Sync {
    fn full() -> bool {
        barrier_mode() == 3
    }

    /// The list continues the previous list of its call (SyncTail). M4DX_LIST_CARRY: the tail
    /// replaces the list-start rules (Sync::default): the barrier still pending, the attachments
    /// written since the last fragment wait, deferred geometry waits and the stages that accessed UAVs
    /// are known. Without it only the pending barrier comes along (the other carries need it) and the
    /// list-start rules stay.
    fn adopt_tail(&mut self, t: SyncTail) {
        self.tailed = true;
        if list_carry() {
            self.pending = t.pending;
            self.app = t.pending;
            self.attachments = t.attachments;
            self.geo_wait = t.geo_wait;
            self.geo_res = t.geo_res;
            if uav_track() {
                self.uav_access = t.uav_access;
            }
            self.uav_geo_deferred = t.uav_geo_deferred;
            self.unmet = t.unmet;
            (self.geo_recent, self.recent_other) = t.recent;
        } else {
            for (a, b) in t.pending.into_iter().flatten() {
                self.need(a, b);
            }
        }
        self.states = t.states;
        crate::passlog::ev(|| {
            let f = |p: Option<(MTLStages, MTLStages)>| p.map_or("-".to_string(), |(a, b)| format!("{:x}:{:x}", a.0, b.0));
            format!("t {} {} {:x} {:x}", f(self.pending[0]), f(self.pending[1]), self.geo_wait.0, self.uav_access.0)
        });
    }

    /// What the next list of the call starts from (after the list's encoders ended).
    fn take_tail(&mut self) -> SyncTail {
        self.merge_held();
        // A set: sorted, so a helper's predicted start state (submit_chunks) doesn't miss on order alone.
        let mut attachments = std::mem::take(&mut self.attachments);
        attachments.sort_unstable();
        SyncTail {
            pending: std::mem::take(&mut self.app),
            attachments,
            geo_wait: self.geo_wait,
            geo_res: std::mem::take(&mut self.geo_res),
            uav_access: self.uav_access,
            uav_geo_deferred: self.uav_geo_deferred,
            states: std::mem::take(&mut self.states),
            unmet: std::mem::take(&mut self.unmet),
            recent: (MTLStages::empty(), false),
        }
    }

    /// The stages an encoder that takes part of a pending barrier passes it on to (its producer
    /// barrier): its own kind's with M4DX_PRODUCER_NARROW in a tailed list, otherwise both kinds.
    fn producer_scope(&self, stages: MTLStages) -> MTLStages {
        if self.tailed && producer_narrow() { stages & (Sync::COMPUTE | Sync::RENDER) } else { Sync::COMPUTE | Sync::RENDER }
    }

    /// The producer stages for an encoder (running `stages`) that took a pending barrier with `before`:
    /// M4DX's own waits go on to both kinds, D3D12's per producer_scope.
    fn producer_for(&self, before: MTLStages, stages: MTLStages) -> MTLStages {
        let both = Sync::COMPUTE | Sync::RENDER;
        // M4DX's own waits of either kind go on to both kinds when an encoder takes any of them: they
        // don't survive the list (SyncTail), and before the split one encoder's producer covered both.
        let own = if before.intersects(self.int_before) { self.int_before & both } else { MTLStages::empty() };
        own | (before & self.int_before & both) | (before & !self.int_before & self.producer_scope(stages))
    }

    /// The pending-barrier slot of encoders running `stages` (Sync::COMPUTE or Sync::RENDER).
    fn kind(stages: MTLStages) -> usize {
        if stages.intersects(Sync::COMPUTE) { 0 } else { 1 }
    }

    /// The stages of each slot.
    const KINDS: [MTLStages; 2] = [Sync::COMPUTE, Sync::RENDER];

    /// A barrier (after, before) as slots: each kind's 'before' stages.
    fn slots(after: MTLStages, before: MTLStages) -> [Option<(MTLStages, MTLStages)>; 2] {
        Sync::KINDS.map(|k| if before.intersects(k) { Some((after, before & k)) } else { None })
    }

    /// Both slots as one barrier.
    fn union(&self) -> Option<(MTLStages, MTLStages)> {
        self.pending.iter().flatten().fold(None, |acc: Option<(MTLStages, MTLStages)>, (a, b)| Some(acc.map_or((*a, *b), |(x, y)| (x | *a, y | *b))))
    }

    /// The slots act separately with M4DX_PRODUCER_NARROW in a tailed list: an encoder takes only its
    /// own kind's barriers (so its producer covers only its kind), and a wait left for the other kind
    /// (often on everything, after a COMMON transition) no longer widens the 'after' stages of later
    /// barriers of this kind. Otherwise they act as one barrier (the union), as before the split.
    fn split(&self) -> bool {
        self.tailed && producer_narrow()
    }

    /// Encoders of slot `k` took their part of the pending barrier, whose union 'after' stages were
    /// `after`: without the split the other slot keeps waiting for the union's 'after' stages (one
    /// barrier, as before). The D3D12 and own parts go too.
    fn taken(&mut self, k: usize, after: MTLStages) {
        self.pending[k] = None;
        if !self.split() {
            if let Some(p) = &mut self.pending[1 - k] {
                p.0 = after;
            }
        }
        self.app[k] = None;
        self.int_before &= !Sync::KINDS[k];
        for u in &mut self.unmet {
            *(if k == 1 { &mut u.here } else { &mut u.taken }) |= u.before & Sync::KINDS[k];
        }
        if k == 0 {
            self.unmet_prune();
        }
        // The pending barrier was taken in full: no recorded D3D12 barrier is left for the list's end.
        if self.pending.iter().all(|p| p.is_none()) {
            self.recorded = None;
        }
    }

    /// The barrier encoders of slot `k` take now (Sync::split).
    fn view(&self, k: usize) -> Option<(MTLStages, MTLStages)> {
        if self.split() { self.pending[k] } else { self.union() }
    }

    /// A wait M4DX's own work needs (not a D3D12 one): it ends with the list (SyncTail).
    fn need_int(&mut self, after: MTLStages, before: MTLStages) {
        Sync::or_into(&mut self.pending, after, before);
        self.int_before |= before & (Sync::COMPUTE | Sync::RENDER);
    }

    fn or_into(slots: &mut [Option<(MTLStages, MTLStages)>; 2], after: MTLStages, before: MTLStages) {
        for (s, n) in slots.iter_mut().zip(Sync::slots(after, before)) {
            if let Some((na, nb)) = n {
                *s = Some(s.map_or((na, nb), |(a, b)| (a | na, b | nb)));
            }
        }
    }

    /// Everything after waits for everything before (M4DX's own passes): the state so far is covered. (M4DX_COPY_TAIL
    /// keeps it aside: `held`.)
    fn pending_all(&mut self) {
        self.hold();
        self.attachments.clear();
        self.geo_clear();
        self.pending = Sync::slots(MTLStages::All, MTLStages::All);
        self.app = [None, None];
        self.int_before = Sync::COMPUTE | Sync::RENDER;
        self.recorded = None;
    }

    /// M4DX_COPY_TAIL: sets the state aside before pending_all replaces it. If some is held already, no encoder
    /// came since, and every barrier since is in it (Sync::barrier).
    fn hold(&mut self) {
        if copy_tail() && self.held.is_none() {
            let none = MTLStages::empty();
            let mut h = Box::new(HeldTail { pending: [None, None], app: [None, None], recorded: None, attachments: Vec::new(), geo_wait: none, geo_res: Vec::new(), geo_recent: none, recent_other: false, uav_access: none, uav_geo_deferred: false, unmet: Vec::new() });
            self.swap_held(&mut h);
            self.held = Some(h);
        }
    }

    fn swap_held(&mut self, h: &mut HeldTail) {
        use std::mem::swap;
        swap(&mut self.pending, &mut h.pending);
        swap(&mut self.app, &mut h.app);
        swap(&mut self.recorded, &mut h.recorded);
        swap(&mut self.attachments, &mut h.attachments);
        swap(&mut self.geo_wait, &mut h.geo_wait);
        swap(&mut self.geo_res, &mut h.geo_res);
        swap(&mut self.geo_recent, &mut h.geo_recent);
        swap(&mut self.recent_other, &mut h.recent_other);
        swap(&mut self.uav_access, &mut h.uav_access);
        swap(&mut self.uav_geo_deferred, &mut h.uav_geo_deferred);
        swap(&mut self.unmet, &mut h.unmet);
    }

    /// The list ends before an encoder took M4DX's own wait: what it covered goes on to the next list.
    fn merge_held(&mut self) {
        let Some(h) = self.held.take() else { return };
        for (a, b) in h.app.into_iter().flatten() {
            Sync::or_into(&mut self.app, a, b);
        }
        for a in h.attachments {
            if !self.attachments.contains(&a) {
                self.attachments.push(a);
            }
        }
        self.geo_wait |= h.geo_wait;
        for (r, a) in h.geo_res {
            match self.geo_res.iter_mut().find(|e| e.0 == r) {
                Some(e) => e.1 |= a,
                None => self.geo_res.push((r, a)),
            }
        }
        self.uav_access |= h.uav_access;
        self.uav_geo_deferred |= h.uav_geo_deferred;
        for u in h.unmet {
            // The barriers since are in both (Sync::barrier): the held one knows more.
            self.unmet.retain(|e| e.resource != u.resource);
            self.unmet.push(u);
        }
    }

    /// What the transition of `resource` out of `state` has to wait for besides the state's stages (Unmet).
    fn unmet_after(&self, resource: u64, state: u32) -> MTLStages {
        self.unmet.iter().find(|u| u.resource == resource).map_or(MTLStages::empty(), |u| {
            // Work at one of the state's stages that waited for it passes it on.
            u.readers | if u.taken.intersects(state_stages(state)) { MTLStages::empty() } else { u.after }
        })
    }

    /// M4DX_UAV_TRACK: a transition of `resource` from UNORDERED_ACCESS into `state` that leaves the accesses before
    /// the last UAV barrier to that barrier, and waits for `after` besides.
    fn note_unmet_uav(&mut self, resource: u64, state: u32, after: MTLStages) {
        let here = state_stages(state) & (Sync::COMPUTE | MTLStages::Fragment);
        let bar = self.unmet.iter().find(|u| u.resource == 0).copied();
        self.note_unmet(resource, state, after | bar.map_or(MTLStages::empty(), |u| u.after), here);
        if let (Some(b), Some(u), true) = (bar, self.unmet.last_mut(), after.is_empty() && !self.partial) {
            if u.resource == resource {
                (u.taken, u.here) = (b.taken & here, b.here & here);
            }
        }
    }

    /// The open render pass ended.
    fn unmet_pass_ended(&mut self) {
        for u in &mut self.unmet {
            u.taken |= std::mem::replace(&mut u.here, MTLStages::empty());
        }
        self.unmet_prune();
    }

    /// Every stage waited: the resource's state says it all again.
    fn unmet_prune(&mut self) {
        self.unmet.retain(|u| !(u.before & !u.taken).is_empty() || !u.readers.is_empty() || u.before.is_empty());
    }

    /// Notes a barrier of `resource` into `state` that waits for `after` and makes `before` wait at once.
    fn note_unmet(&mut self, resource: u64, state: u32, after: MTLStages, before: MTLStages) {
        if !sync_chain() {
            return;
        }
        let old = self.unmet.iter().position(|u| u.resource == resource).map(|i| self.unmet.remove(i)).filter(|_| self.partial);
        // The next transition waits for the state's own stages anyway.
        if !state_stages(state).contains(after) || resource == 0 || old.is_some() {
            if self.unmet.len() >= UNMET_MAX {
                // Too many to keep: the oldest one's next transition waits for everything, as a wait of its own now.
                let u = self.unmet.remove(0);
                self.need_recorded(u.after | u.readers, Sync::COMPUTE | Sync::RENDER);
            }
            let none = MTLStages::empty();
            let (a, b, readers) = old.map_or((none, none, none), |u| (u.after, u.before, u.readers));
            self.unmet.push(Unmet { resource, after: after | a, before: before | b, taken: none, here: none, readers });
        }
    }

    /// Notes a transition M4DX_READ_NOOP leaves out.
    fn note_left_out(&mut self, resource: u64, before: u32, after: u32) {
        let (was, is) = (state_stages(before), state_stages(after));
        let more = was & !is;
        match self.unmet.iter_mut().find(|u| u.resource == resource) {
            Some(u) if self.partial => u.readers |= more,
            Some(u) => {
                if u.taken.intersects(was) {
                    // The work that took it is among the readers.
                    u.after = MTLStages::empty();
                }
                u.before &= is;
                u.readers |= more;
            }
            None if !more.is_empty() => {
                self.note_unmet(resource, after, more, MTLStages::empty());
                if let Some(u) = self.unmet.iter_mut().find(|u| u.resource == resource) {
                    (u.after, u.readers) = (MTLStages::empty(), more);
                }
            }
            None => {}
        }
    }

    /// M4DX_COPY_TAIL: M4DX's own work just encoded (Sync::transfer) wrote a UAV for the app (ClearUnorderedAccessView,
    /// a kernel or a copy): the next list's UAV barrier or transition out of UNORDERED_ACCESS must wait for it.
    fn held_uav_write(&mut self) {
        if let Some(h) = &mut self.held {
            h.uav_access |= Sync::COMPUTE;
        }
    }

    /// M4DX_COPY_NARROW: a copy reading `src` and writing `dst` (D3D12 resources: not a query heap)
    /// may take the narrow rule (Sync::copy). Each resource either was transitioned into its copy state
    /// earlier in this call, or had no transition in this call and is an upload-heap source or a
    /// readback-heap destination (which no shader writes or reads). A GPU resource with no transition
    /// in the call is not enough: applications skip barriers around copies (our bctest and gathertest
    /// copy into a COPY_DEST texture and sample it without one), so the "it can only be in a copy state"
    /// argument doesn't hold in practice (a former =2 that trusted it failed both).
    fn copy_known(&self, src: u64, dst: u64) -> bool {
        if !(self.tailed && copy_narrow()) || src == 0 || dst == 0 {
            return false;
        }
        let st = |r: u64| self.states.iter().rev().find(|(h, _)| *h == r).map(|(_, s)| *s);
        let heap = |r: u64| unsafe { handles::buffer(r) }.and_then(|b| b.heap.as_ref().map(|h| h.kind));
        let src_ok = match st(src) {
            Some(s) => s & 0x800 != 0,
            None => heap(src) == Some(wire::M4DX_HEAP_UPLOAD),
        };
        let dst_ok = match st(dst) {
            Some(s) => s == 0x400,
            None => heap(dst) == Some(wire::M4DX_HEAP_READBACK),
        };
        if !(src_ok && dst_ok) {
            crate::passlog::ev(|| format!("Yf {src:x} {dst:x} {:?} {:?} {:?} {:?}", st(src), st(dst), heap(src), heap(dst)));
        }
        src_ok && dst_ok
    }

    /// M4DX_COPY_NARROW: a copy whose resources are in copy states by recorded barriers (copy_known).
    /// Those barriers are in the pending barrier already and order the copy after the work that
    /// wrote its source or used its destination; it also waits for earlier copies (copy after copy
    /// into the same destination needs no barrier in COPY_DEST). Earlier work it doesn't depend on may
    /// overlap it. Later work still waits for the copy itself (its Blit stage only, an own wait that
    /// ends with the list), for applications that use a copy's result without the barrier D3D12
    /// requires. `cont`: it follows other work in the open compute encoder.
    fn copy(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>, cont: bool, acc: &CopyAccess) {
        crate::passlog::ev(|| "Y".to_string());
        if cont && self.copy_follows(enc, acc) {
            crate::passlog::ev(|| "tes".to_string());
            crate::stats::barrier_kind("relax_c", 0, 0);
        } else if cont {
            if barrier_mode() != 2 {
                // M4DX_DISPATCH_OVERLAP: a deferred barrier may still order earlier dispatches.
                let compute_pending = self.pending[0].is_some() || self.dov.pre;
                let after = if compute_pending { MTLStages::Dispatch | MTLStages::Blit } else { MTLStages::Blit };
                crate::passlog::ev(|| "te".to_string());
                crate::stats::barrier_kind("enc_copy", after.bits() as u64, MTLStages::Blit.bits() as u64);
                enc.barrierAfterEncoderStages_beforeEncoderStages_visibilityOptions(after, MTLStages::Blit, MTL4VisibilityOptions::Device);
            }
        } else {
            crate::stats::count(crate::stats::ENCODERS, 1);
            note_encoder(enc);
            self.qcov = None;
            self.copy_start(enc, acc);
        }
        self.need(MTLStages::Blit, MTLStages::Blit);
        self.emit(enc, Sync::COMPUTE);
        self.need_int(MTLStages::Blit, Sync::COMPUTE | Sync::RENDER);
        if dispatch_overlap() {
            self.dov.unknown();
        }
    }

    /// A nonzero D3D12 state made only of read states (vertex/constant, index, depth read, shader
    /// resources, indirect argument, copy source, resolve source).
    fn read_only(state: u32) -> bool {
        const READS: u32 = 0x1 | 0x2 | 0x20 | 0x40 | 0x80 | 0x200 | 0x800 | 0x2000;
        state != 0 && state & !READS == 0
    }

    /// M4DX_READ_NOOP: a transition `before` -> `after` between read-only states that orders nothing.
    /// Only reads of the resource are on either side, so the transition needs no barrier if every stage
    /// that may read it in `after` already waited for its last writer: the barrier that made it
    /// readable in `before` made the stages of `before` wait. Not all of them at once under narrow
    /// barrier stages (`narrow`): a transition into NON_PIXEL_SHADER_RESOURCE defers its geometry wait
    /// to draws whose vertex-side shaders access SRVs/UAVs (strict_stages), which vertex/index buffer
    /// fetch, constant buffer reads and indirect arguments never are. So the geometry stages that
    /// `after` makes wait at once must be among those `before` did. E.g. VERTEX_AND_CONSTANT_BUFFER ->
    /// + NON_PIXEL/PIXEL_SHADER_RESOURCE (Hellblade) skips; NON_PIXEL|PIXEL_SHADER_RESOURCE ->
    /// VERTEX_AND_CONSTANT_BUFFER (HZD, after UNORDERED_ACCESS -> SRV) doesn't.
    fn read_noop_skips(before: u32, after: u32, narrow: bool) -> bool {
        if !(Sync::read_only(before) && Sync::read_only(after)) || !state_stages(before).contains(state_stages(after)) {
            return false;
        }
        let geometry = MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh;
        !narrow || strict_stages(before).contains(strict_stages(after) & geometry)
    }

    /// M4DX_UAV_TRACK: a transition out of UNORDERED_ACCESS waits only for the UAV accesses since the
    /// last UAV barrier when only shaders read the resource in `after` and the UAV barriers made all of
    /// them wait for the earlier ones. Under narrow barrier stages a UAV barrier defers its geometry wait
    /// (geo_wait) to draws whose vertex-side shaders access SRVs/UAVs, until a full barrier.
    /// `geo_deferred` (Sync::uav_geo_deferred): one may be deferred. Then a state that makes geometry
    /// stages wait at once (strict_stages: VERTEX_AND_CONSTANT_BUFFER's vertex fetch and constant reads)
    /// waits for every shader stage.
    fn uav_track_masks(after: u32, geo_deferred: bool) -> bool {
        let geometry = MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh;
        after & !(0x1 | 0x8 | 0x40 | 0x80) == 0 && !(geo_deferred && strict_stages(after).intersects(geometry))
    }

    /// A UAV barrier (no resource, both states UNORDERED_ACCESS), unless M4DX_UAV_FULL=1.
    fn uav_barrier(resource: u64, before: u32, after: u32) -> bool {
        resource == 0 && before == 0x8 && after == 0x8 && !uav_full()
    }

    fn need(&mut self, after: MTLStages, before: MTLStages) {
        Sync::or_into(&mut self.pending, after, before);
        Sync::or_into(&mut self.app, after, before);
    }

    /// `need` for a D3D12 barrier: also remembered in `recorded` for the list's end.
    fn need_recorded(&mut self, after: MTLStages, before: MTLStages) {
        self.need(after, before);
        let (a, b) = self.recorded.unwrap_or((MTLStages::empty(), MTLStages::empty()));
        self.recorded = Some((a | after, b | before));
    }

    /// At the end of a list: the part of the D3D12 barriers recorded in it that no encoder has waited
    /// for yet. D3D12 orders the next lists of the call (and of later calls) by it, and nothing else
    /// would: the next list starts with a fresh Sync, and the ExecuteCommandLists barrier only comes
    /// with the next call. The list-start rule and the waits after M4DX's own passes that are still
    /// pending are left out, as before (D3D12 doesn't require them across lists).
    fn tail(&self) -> Option<(MTLStages, MTLStages)> {
        let own = Sync::tail_of(self.recorded, &self.pending);
        let held = self.held.as_ref().and_then(|h| Sync::tail_of(h.recorded, &h.pending));
        match (own, held) {
            (Some((a, b)), Some((c, d))) => Some((a | c, b | d)),
            (own, held) => own.or(held),
        }
    }

    fn tail_of(recorded: Option<(MTLStages, MTLStages)>, pending: &[Option<(MTLStages, MTLStages)>; 2]) -> Option<(MTLStages, MTLStages)> {
        let (a, b) = recorded?;
        let pb = pending.iter().flatten().fold(MTLStages::empty(), |m, p| m | p.1);
        let b = b & pb;
        (!b.is_empty() && !a.is_empty()).then_some((a, b))
    }

    /// The tail of the previous list's carried render pass: still pending in this list.
    fn inherit(&mut self, t: Option<(MTLStages, MTLStages)>) {
        if let Some((a, b)) = t {
            self.need_recorded(a, b);
        }
    }

    /// A recorded D3D12 barrier: a transition of `resource` (0 for UAV/aliasing barriers).
    fn barrier(&mut self, resource: u64, before: u32, after: u32) {
        if resource == 0 {
            // M4DX_BARRIER_RELAX=c: an aliasing (or UAV) barrier: the next copy waits for the earlier ones.
            self.crun = None;
        }
        if dispatch_overlap() {
            let tracked = |st: u32| st != 0 && st & !(0x8 | 0x40 | 0x80) == 0;
            if resource != 0 && tracked(before) && tracked(after) {
                self.dov.trans.push(resource);
            } else if resource != 0 {
                // From or to a state whose accesses aren't tracked (constant/vertex/index buffer,
                // indirect arguments, copies, COMMON...): a dispatch may use it unseen.
                self.dov.other = true;
            } else if !Sync::uav_barrier(resource, before, after) {
                self.dov.other = true;
            }
        }
        if resource != 0 && self.tailed && copy_narrow() {
            match self.states.iter_mut().find(|(h, _)| *h == resource) {
                Some(e) => e.1 = after,
                None => self.states.push((resource, after)),
            }
        }
        // M4DX_READ_NOOP (default on): a transition between read-only states that orders nothing (read_noop_skips;
        // Hellblade: VERTEX_AND_CONSTANT_BUFFER -> + NON_PIXEL/PIXEL_SHADER_RESOURCE, ~22 per frame, each
        // one ending the open render pass). Not with M4DX_BARRIERS=none|always.
        if resource != 0 && read_noop() && barrier_mode() < 2 && Sync::read_noop_skips(before, after, narrow_stages()) {
            crate::stats::barrier_kind("read_noop", before as u64, after as u64);
            crate::passlog::ev(|| "n".to_string());
            self.note_left_out(resource, before, after);
            if let Some(mut h) = self.held.take() {
                self.swap_held(&mut h);
                self.note_left_out(resource, before, after);
                self.swap_held(&mut h);
                self.held = Some(h);
            }
            return;
        }
        self.barrier_waits(resource, before, after);
        if let Some(mut h) = self.held.take() {
            crate::passlog::ev(|| "h".to_string());
            self.swap_held(&mut h);
            self.barrier_waits(resource, before, after);
            self.swap_held(&mut h);
            self.held = Some(h);
        }
    }

    /// The waits of `barrier`, on the state of the list (or on `held`, swapped in).
    fn barrier_waits(&mut self, resource: u64, before: u32, after: u32) {
        // A UAV barrier (texture 0, both states UNORDERED_ACCESS) orders UAV accesses, which only shaders
        // make: shader stages on both sides. M4DX_UAV_FULL=1: a full barrier, as before.
        let (mut a, b) = if resource == 0 && before == 0x8 && after == 0x8 && !uav_full() {
            (state_stages(0x8), state_stages(0x8))
        } else if resource == 0 {
            (MTLStages::All, MTLStages::All)
        } else {
            (state_stages(before), state_stages(after))
        };
        // Only from held_uav_write: a UAV clear may be a copy.
        if before == 0x8 && self.uav_access.contains(MTLStages::Blit) {
            a |= MTLStages::Blit;
        }
        let unmet = if resource != 0 { self.unmet_after(resource, before) } else { MTLStages::empty() };
        if self.uav_tracked() && before == 0x8 {
            // M4DX_UAV_TRACK: UAV accesses before the barrier were made by the stages in uav_access;
            // earlier ones are ordered by the last UAV barrier, which made every later shader stage wait.
            if resource == 0 && after == 0x8 && !uav_full() {
                a = self.uav_access;
                // Its 'before' is every shader stage: all later accesses are ordered after these.
                self.uav_access = MTLStages::empty();
                crate::passlog::ev(|| format!("u {:x}", a.0));
                if a.is_empty() {
                    return;
                }
            } else if resource != 0 && Sync::uav_track_masks(after, narrow_stages() && (self.uav_geo_deferred || sync_chain() && self.geo_deferred(resource))) {
                // A transition to shader-read (or UAV) states: only shaders consume it, and the last UAV
                // barrier made them all wait for the accesses it covered (uav_track_masks). Not reset (one
                // resource).
                a &= self.uav_access;
                crate::passlog::ev(|| format!("u {:x}", a.0));
                if a.is_empty() {
                    // Vertex shaders that read it now rely on the UAV barrier's deferred wait: a pass continued from
                    // the previous list has to end for them too, not only for those that access UAVs (adopt_carry).
                    self.recent_other |= pass_war() && state_stages(after).intersects(MTLStages::Vertex);
                    self.note_unmet_uav(resource, after, unmet);
                    return;
                }
            } else if resource != 0 && Sync::uav_track_masks(after, false) {
                // Census: transitions kept whole because a UAV barrier's geometry wait is still deferred.
                crate::stats::barrier_kind("uav_track_keep", before as u64, after as u64);
            }
        }
        if !(unmet & !a).is_empty() {
            crate::passlog::ev(|| format!("ux {resource:x} {before:x} {after:x} {:x} {:x}", a.0, (unmet & !a).0));
        }
        a |= unmet;
        if a == MTLStages::All && b == MTLStages::All {
            // Everything later waits for everything earlier, every UAV access included.
            self.uav_geo_deferred = false;
        }
        if !narrow_stages() || after == 0 || b == MTLStages::All || Sync::full() || barrier_mode() == 2 {
            self.need_recorded(a, b);
            if resource != 0 {
                self.note_unmet(resource, after, a, b);
            }
            return;
        }
        // Narrow: vertex-side stages reach SRV (NON_PIXEL_SHADER_RESOURCE) and UAV states only
        // through shader accesses, which `draw` waits for where a pipeline makes them. Other states
        // that include them (vertex/constant/index buffers, indirect arguments, stream output) keep
        // the wait on the whole pass.
        let geometry = MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh;
        let defer = b & geometry & !strict_stages(after);
        if !defer.is_empty() {
            if self.rr && resource != 0 && !Sync::uav_barrier(resource, before, after) && (self.geo_res.len() < RR_MAX || self.geo_res.iter().any(|e| e.0 == resource)) {
                // M4DX_RR_NARROW: only draws whose vertex-side stages may read `resource` wait.
                match self.geo_res.iter_mut().find(|e| e.0 == resource) {
                    Some(e) => e.1 |= a,
                    None => self.geo_res.push((resource, a)),
                }
                crate::passlog::ev(|| format!("gr {resource:x} {:x}", a.0));
            } else {
                self.geo_wait |= a;
            }
            self.geo_recent |= a;
            self.recent_other |= !Sync::uav_barrier(resource, before, after);
            self.uav_geo_deferred |= Sync::uav_barrier(resource, before, after);
        }
        self.need_recorded(a, b & !defer);
        if resource != 0 && before == 0x8 && self.uav_tracked() && !a.contains(Sync::SHADERS) {
            self.note_unmet_uav(resource, after, a);
        } else if resource != 0 {
            self.note_unmet(resource, after, a, b & !defer);
        } else if Sync::uav_barrier(resource, before, after) {
            // With the one before, where that is still waited for.
            let was = self.unmet.iter().find(|u| u.resource == 0).map_or(MTLStages::empty(), |u| u.after);
            self.note_unmet(0, after, a | was, b & !defer);
        }
    }

    /// Narrow: a draw whose vertex-side shaders may access SRVs or UAVs takes the deferred geometry
    /// wait. A queue barrier in the open encoder orders the draws after it against earlier encoders
    /// (bench/ovbarrier.m: Fragment -> Vertex this way is honoured); the waits deferred here were all
    /// recorded before the pass began (in_pass folds the others back). The encoder's end passes the
    /// wait on to later vertex-side work (`end`, geo_pass).
    ///
    /// M4DX_RR_NARROW: the per-resource waits (`geo_res`) only when `reads` (the resources the draw's
    /// vertex-side stages may read, uavres::ANY for unknown) names one of them; the queue barrier then
    /// also covers every entry whose 'after' stages it waits for.
    fn draw(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>, geo_reads: bool, reads: impl FnOnce(&mut Vec<u64>)) {
        if !geo_reads || (self.geo_wait.is_empty() && self.geo_res.is_empty()) {
            return;
        }
        if compute_producer() {
            // M4DX_COMPUTE_PRODUCER: the dispatches before this pass ended with a producer barrier for all later vertex-side
            // work (`end`), so a wait for dispatches only is kept already. As a queue barrier of this encoder Metal 4 would
            // merge it with the pass's fragment wait (`emit`): the vertex work would then wait for earlier fragment work too.
            // M4DX's own dispatches (`internal`, `transfer`) are in waits of more stages, which stay.
            let had = self.geo_res.len() + !self.geo_wait.is_empty() as usize;
            if MTLStages::Dispatch.contains(self.geo_wait) {
                self.geo_wait = MTLStages::empty();
            }
            self.geo_res.retain(|e| !MTLStages::Dispatch.contains(e.1));
            crate::passlog::ev(|| format!("vp {}", had - self.geo_res.len() - !self.geo_wait.is_empty() as usize));
            if !self.geo_pending() {
                return;
            }
        }
        let mut after = std::mem::replace(&mut self.geo_wait, MTLStages::empty());
        if !self.geo_res.is_empty() {
            // The resources the draw's vertex-side stages may read, into a buffer kept across draws.
            let mut keys = std::mem::take(&mut self.rr_keys);
            keys.clear();
            reads(&mut keys);
            let any = keys.contains(&crate::uavres::ANY);
            let mut hit = 0usize;
            for e in &self.geo_res {
                if any || keys.contains(&e.0) {
                    after |= e.1;
                    hit += 1;
                }
            }
            // Census: per draw that the base rule would have made wait, whether its vertex-side
            // stages read a transitioned resource (hit), may read any (any) or none of them (miss).
            crate::passlog::ev(|| {
                let all = self.geo_res.iter().fold(MTLStages::empty(), |a, e| a | e.1);
                let kind = if any { "any" } else if hit > 0 { "hit" } else { "miss" };
                format!("V {kind} {:x} {:x} {} {}", (after | all).0, after.0, hit, self.geo_res.len())
            });
            if !after.is_empty() {
                self.geo_res.retain(|e| !after.contains(e.1));
            }
            self.rr_keys = keys;
        }
        if after.is_empty() {
            return;
        }
        self.geo_pass = true;
        let geometry = MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh;
        crate::passlog::ev(|| format!("v {:x} {:x}", after.0, geometry.0));
        barrier("geo_draw", enc, after, geometry);
    }

    /// Puts back vertex-side waits (Interp::geo_again).
    fn geo_due(&mut self, waits: Vec<(u64, MTLStages)>) {
        for (r, a) in waits {
            if let Some(e) = self.geo_res.iter_mut().find(|e| e.0 == r) {
                e.1 |= a;
            } else if r != 0 && self.geo_res.len() < RR_MAX {
                self.geo_res.push((r, a));
            } else {
                self.geo_wait |= a;
            }
        }
    }

    /// A deferred geometry wait may be `resource`'s.
    fn geo_deferred(&self, resource: u64) -> bool {
        !self.geo_wait.is_empty() || self.geo_res.iter().any(|e| e.0 == resource)
    }

    /// A deferred geometry wait is pending (for some draw).
    fn geo_pending(&self) -> bool {
        !self.geo_wait.is_empty() || !self.geo_res.is_empty()
    }

    /// A full barrier on the next encoder covers every deferred geometry wait: that encoder waits for
    /// everything and its producer barrier orders all later work.
    fn geo_clear(&mut self) {
        self.geo_wait = MTLStages::empty();
        self.geo_res.clear();
        self.geo_recent = MTLStages::empty();
        self.recent_other = false;
        // A full barrier: everything later waits for all earlier UAV accesses too.
        self.uav_access = MTLStages::empty();
        self.uav_geo_deferred = false;
        self.unmet.clear();
    }

    /// Every shader stage (UNORDERED_ACCESS's stages).
    const SHADERS: MTLStages = MTLStages::Vertex.union(MTLStages::Object).union(MTLStages::Mesh).union(MTLStages::Fragment).union(MTLStages::Dispatch);

    /// M4DX_UAV_TRACK (default on in queue mode) with the default barrier mode.
    fn uav_tracked(&self) -> bool {
        uav_track() && !Sync::full() && barrier_mode() == 0 && !list_sync_full()
    }

    /// A draw with a pipeline whose vertex-side (`geo`) or any (`any`) stages bind UAVs (M4DX_UAV_TRACK).
    fn note_draw_uavs(&mut self, geo: bool, any: bool) {
        if !uav_track() {
            return;
        }
        if geo {
            self.uav_access |= MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh;
        }
        if any {
            self.uav_access |= MTLStages::Fragment;
        }
    }

    /// Stages a compute encoder runs (dispatches, copies).
    const COMPUTE: MTLStages = MTLStages::Dispatch.union(MTLStages::Blit);
    /// Stages a render encoder runs.
    const RENDER: MTLStages =
        MTLStages::Vertex.union(MTLStages::Object).union(MTLStages::Mesh).union(MTLStages::Fragment).union(MTLStages::Tile);

    /// Applies the pending barrier to a new or continuing encoder running `stages`. It takes only the
    /// stages it runs; the rest stays pending for the next encoder of the other kind. It then passes
    /// the ordering on to all later work with a producer barrier when it ends (end_encoder).
    /// Returns the queue barrier it issued, (after, before).
    fn emit(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>, stages: MTLStages) -> Option<(MTLStages, MTLStages)> {
        if Sync::full() {
            barrier("emit_full", enc, MTLStages::All, MTLStages::All);
            self.pending = [None, None];
            self.app = [None, None];
            self.int_before = MTLStages::empty();
            self.recorded = None;
            self.held = None;
            return Some((MTLStages::All, MTLStages::All));
        }
        let k = Sync::kind(stages);
        let mut issued = None;
        if let Some((after, before)) = self.view(k) {
            let now = before & stages;
            if !now.is_empty() {
                if stages != Sync::COMPUTE || self.qbar(enc, after, now) {
                    crate::passlog::ev(|| format!("Q {:x} {:x}", after.0, now.0));
                    barrier("emit", enc, after, now);
                    issued = Some((after, now));
                } else {
                    crate::passlog::ev(|| format!("Qs {:x} {:x}", after.0, now.0));
                }
            }
            if now.intersects(MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh) {
                self.geo_drawn = false;
            }
            self.producer |= self.producer_for(before, stages);
            if before.intersects(self.int_before) {
                // M4DX's own wait is taken, and this encoder's end passes it on to everything later (producer_for).
                self.held = None;
            }
            // The rest (the other kind's stages) stays pending for the next encoder of that kind.
            self.taken(k, after);
        }
        issued
    }

    /// M4DX_BARRIER_RELAX=q: whether the compute encoder `enc` needs a queue barrier (after, before) now, and if
    /// so, notes it as issued (the caller issues it). A consumer queue barrier orders the encoder's later commands
    /// in `before` after the `after` stages of the work committed to the queue before the encoder, which doesn't
    /// change while the encoder is open: once one made the encoder's Dispatch (Blit) stage wait for `after`, a
    /// later one waits for nothing more there, and the first one's Device visibility already covered those
    /// writes. The work earlier in the encoder is ordered by encoder barriers, which stay. Only barriers noted
    /// here count (others in the encoder are ignored: fewer barriers are taken for covered, never more).
    fn qbar(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>, after: MTLStages, before: MTLStages) -> bool {
        if !relax(RELAX_Q) {
            return true;
        }
        let addr = enc as *const _ as *const u8 as usize;
        let here = [MTLStages::Dispatch, MTLStages::Blit];
        let mut cov = match self.qcov {
            Some((a, c)) if a == addr => c,
            _ => [MTLStages::empty(); 2],
        };
        let covered = here.iter().zip(&cov).all(|(s, c)| !before.contains(*s) || c.contains(after));
        if covered && before.intersects(Sync::COMPUTE) {
            crate::stats::barrier_kind("relax_q", after.bits() as u64, before.bits() as u64);
            return false;
        }
        for (s, c) in here.iter().zip(cov.iter_mut()) {
            if before.contains(*s) {
                *c |= after;
            }
        }
        self.qcov = Some((addr, cov));
        true
    }

    /// The compute encoder `enc` began with a queue barrier on everything earlier (Sync::internal, the
    /// ExecuteCommandLists barrier's encoder): M4DX_BARRIER_RELAX=q's coverage.
    fn qcov_all(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>) {
        self.qcov = Some((enc as *const _ as *const u8 as usize, [MTLStages::All; 2]));
    }

    /// M4DX_BARRIER_RELAX=c: the copy `acc` about to be encoded in compute encoder `enc` needs no encoder barrier.
    /// Only copies were encoded in the encoder since its last encoder barrier (or its start; earlier encoders are
    /// ordered by queue barriers, unchanged), and none of them writes what this one reads or writes, or reads
    /// what this one writes (CopyAccess::conflicts: same buffer range or texture subresource). Copies of
    /// different resources need no order between them (D3D12 orders even those only by barriers); aliasing and
    /// UAV barriers end the run (Sync::barrier). Otherwise the caller issues the encoder barrier and the copy
    /// starts a new run.
    fn copy_follows(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>, acc: &CopyAccess) -> bool {
        let addr = enc as *const _ as *const u8 as usize;
        if !(relax(RELAX_C) && acc.known()) {
            self.crun = None;
            return false;
        }
        if let Some((a, run)) = &mut self.crun {
            if *a == addr && !run.iter().any(|e| acc.conflicts(e)) {
                run.push(*acc);
                return true;
            }
        }
        self.crun = Some((addr, vec![*acc]));
        false
    }

    /// M4DX_BARRIER_RELAX=c: a copy `acc` opened compute encoder `enc`: the first of a run.
    fn copy_start(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>, acc: &CopyAccess) {
        self.crun = (relax(RELAX_C) && acc.known()).then(|| (enc as *const _ as *const u8 as usize, vec![*acc]));
    }

    /// M4DX_BARRIER_RELAX=f: the open render pass ends after `draws` draws. If it began with a queue barrier
    /// making its fragment work wait for all earlier fragment work (`rtf`), drew something after it, and ends
    /// with a producer barrier that makes later fragment work wait for it (Sync::end), every later pass's
    /// fragment work is ordered after the fragment work before this pass: the render-target order rule
    /// (Sync::pass) needs to remember only the attachments written since, this pass's own.
    fn rt_fence(&mut self, draws: u32) {
        let Some(keep) = self.rtf.take() else { return };
        if draws == 0 || !self.producer.contains(MTLStages::Fragment) || !relax(RELAX_F) || Sync::full() {
            return;
        }
        let n = self.attachments.len();
        self.attachments.retain(|a| keep.contains(a));
        crate::passlog::ev(|| format!("fa {}", n - self.attachments.len()));
    }

    /// `end` for an encoder whose Sync goes on with the list. M4DX_ONE_PRODUCER: Metal 4 treats two producer barriers of
    /// one encoder as a single one with the union of their stages (bench/vfover.m, M2 Pro and M5 Max, macOS 27.2.1). Vertex ->
    /// Vertex and Fragment -> Fragment together also make the next pass's vertex work wait for this pass's fragment work.
    /// So only the first is issued here; the rest goes back to the pending barrier, and the next encoder of each kind takes
    /// it as a queue barrier at its start (a producer and a consumer barrier aren't merged) and passes it on, as with a
    /// D3D12 barrier recorded after the pass. Only with a tail: what is still pending then reaches the next list.
    fn end_handing(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>, stages: MTLStages) {
        self.hand_over = one_producer() && self.tailed && self.split() && barrier_mode() == 0 && !Sync::full();
        self.end(enc, stages);
        self.hand_over = false;
    }

    /// The open app encoder (running `stages`) ends: the producer barrier, if it waited for one.
    fn end(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>, stages: MTLStages) {
        let mut geo_issued = false;
        self.qcov = None;
        self.crun = None;
        self.rtf = None;
        if stages == Sync::RENDER {
            self.unmet_pass_ended();
        }
        let mut before = std::mem::replace(&mut self.producer, MTLStages::empty());
        let geometry = MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh;
        if stages == Sync::COMPUTE && compute_producer() {
            before |= geometry;
            // The order fuzz has to notice when this barrier is missing.
            #[cfg(test)]
            if std::env::var("M4DX_TEST_DROP_COMPUTE").is_ok() {
                before &= !geometry;
            }
        }
        if self.rr && stages == Sync::RENDER && before.intersects(geometry) && std::mem::take(&mut self.geo_drawn) && !Sync::full() && barrier_mode() == 0 {
            // M4DX_RR_NARROW: this render encoder's vertex-side stages waited for the barrier it took
            // (its queue barrier was before them), so later vertex-side work waits for those stages only,
            // not for this encoder's fragment work as well: the next passes' vertex work may overlap it.
            // Later fragment (and other) work still waits for all of this encoder's stages.
            let geo = (before & geometry) | if std::mem::take(&mut self.geo_pass) { geometry } else { MTLStages::empty() };
            crate::stats::count(crate::stats::BARRIERS, 1);
            crate::stats::barrier_kind("end_geo", geometry.bits() as u64, geo.bits() as u64);
            crate::passlog::ev(|| format!("p {:x} r", geo.0));
            enc.barrierAfterStages_beforeQueueStages_visibilityOptions(geometry, geo, MTL4VisibilityOptions::Device);
            before &= !geometry;
            geo_issued = true;
        }
        if std::mem::take(&mut self.geo_pass) && !before.contains(geometry) && !Sync::full() && barrier_mode() != 2 {
            // Narrow: this encoder's vertex-side stages took the deferred geometry wait (`draw`); later
            // vertex-side work waits for them only, not for this encoder's fragment work.
            let vis = if barrier_mode() == 1 { MTL4VisibilityOptions::None } else { MTL4VisibilityOptions::Device };
            crate::stats::count(crate::stats::BARRIERS, 1);
            crate::stats::barrier_kind("end_geo", geometry.bits() as u64, geometry.bits() as u64);
            crate::passlog::ev(|| format!("p {:x}", geometry.0));
            enc.barrierAfterStages_beforeQueueStages_visibilityOptions(geometry, geometry, vis);
            geo_issued = true;
        }
        if before.is_empty() || Sync::full() || barrier_mode() == 2 {
            return;
        }
        if geo_issued && self.hand_over && !before.intersects(geometry) {
            crate::stats::barrier_kind("end_handed", stages.bits() as u64, before.bits() as u64);
            crate::passlog::ev(|| format!("Ph {:x}", before.0));
            self.need_recorded(stages, before);
            return;
        }
        let vis = if barrier_mode() == 1 { MTL4VisibilityOptions::None } else { MTL4VisibilityOptions::Device };
        crate::stats::count(crate::stats::BARRIERS, 1);
        crate::stats::barrier_kind("end", stages.bits() as u64, before.bits() as u64);
        crate::passlog::ev(|| format!("P {:x}", before.0));
        enc.barrierAfterStages_beforeQueueStages_visibilityOptions(stages, before, vis);
    }

    /// A barrier recorded while a render pass is open, applied to the draws after it. A queue barrier
    /// orders them against earlier encoders but not against the earlier draws of this pass; for those
    /// an encoder barrier works between fragment stages, but Metal doesn't honour Fragment→Vertex
    /// inside one render encoder (bench/fvbarrier.m). Returns false when the pass has to end (the
    /// pending barrier then goes on the next encoder).
    ///
    /// UAV accesses of different pixels by draws of one pass: syncbench `ip` (research/m3vm4_sync.md) found
    /// in-pass barriers, this encoder barrier included, don't order them; through M4DX, inpasstest found
    /// this encoder barrier honoured but not the queue barriers of a continued pass (carry_in, scenario E).
    /// `split` (M4DX_INPASS_SPLIT=1, and a draw of the pass may have written UAVs) ends the pass instead
    /// whenever the barrier orders render stages after render stages. (After draws that only read UAVs
    /// the barrier stays, and the first later draw of the pass that may write UAVs ends it:
    /// Interp::inpass_war.)
    fn in_pass(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>, split: bool) -> bool {
        self.inpass_rr = false;
        // M4DX_RR_NARROW: such waits on fragment work end the pass anyway (below); they stay deferred
        // instead, for the draws of the next encoders that need them (a queue barrier there orders
        // them against this one).
        if self.rr && self.geo_recent.intersects(MTLStages::Fragment) {
            crate::passlog::ev(|| format!("ge {:x}", self.geo_recent.0));
            return false;
        }
        // Narrow: waits deferred while this pass is open may be on its own earlier draws, which a
        // queue barrier doesn't order: they go back to the pending barrier, as without narrowing.
        if !self.geo_recent.is_empty() {
            let a = std::mem::replace(&mut self.geo_recent, MTLStages::empty());
            self.recent_other = false;
            self.need_recorded(a, MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh);
        }
        let Some((after, before)) = self.view(1) else { return true };
        let geometry = MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh;
        if before.intersects(geometry) && after.intersects(MTLStages::Fragment) {
            return false;
        }
        if Sync::full() {
            return false;
        }
        if after.intersects(Sync::RENDER) && before.intersects(Sync::RENDER) {
            if split {
                crate::stats::count(crate::stats::INPASS_SPLIT, 1);
                crate::passlog::ev(|| format!("js {:x} {:x}", after.0, before.0));
                return false;
            }
            self.inpass_rr = true;
            self.inpass_last = (after, before & Sync::RENDER);
        }
        let render = MTLStages::Fragment | geometry;
        // Later non-render work (dispatches, copies) still needs it as well (it stays pending).
        self.producer |= self.producer_for(before, Sync::RENDER);
        self.taken(1, after);
        if before.intersects(render) {
            crate::passlog::ev(|| format!("q {:x} {:x}", after.0, (before & render).0));
            barrier("in_pass", enc, after, before & render);
        }
        if before.intersects(geometry) {
            self.geo_drawn = false;
        }
        if after.intersects(MTLStages::Fragment) && before.intersects(MTLStages::Fragment) && barrier_mode() != 2 {
            let vis = if barrier_mode() == 1 { MTL4VisibilityOptions::None } else { MTL4VisibilityOptions::Device };
            crate::stats::barrier_kind("enc_in_pass", MTLStages::Fragment.bits() as u64, MTLStages::Fragment.bits() as u64);
            enc.barrierAfterEncoderStages_beforeEncoderStages_visibilityOptions(MTLStages::Fragment, MTLStages::Fragment, vis);
        }
        true
    }

    /// M4DX_PASS_KEEP: a transition recorded in the open render pass that no draw of the pass depends on
    /// (Interp::keep_ok) is applied to the pass's later draws as a queue barrier against earlier encoders,
    /// plus an encoder barrier from the pass's fragment work (see below). Its deferred geometry waits stay deferred: the draws whose vertex-side
    /// shaders read the resource take them (Sync::draw), and their producers are earlier encoders too.
    /// Compute stages stay pending, as in in_pass.
    /// Returns (after, render part of before) of what it applied.
    fn keep_in_pass(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>) -> Option<(MTLStages, MTLStages)> {
        self.inpass_rr = false;
        self.geo_recent = MTLStages::empty();
        self.recent_other = false;
        let (after, before) = self.view(1)?;
        crate::passlog::ev(|| "kb".to_string());
        let render = before & Sync::RENDER;
        self.producer |= self.producer_for(before, Sync::RENDER);
        self.taken(1, after);
        if !render.is_empty() {
            crate::passlog::ev(|| format!("q {:x} {:x}", after.0, render.0));
            barrier("in_pass_keep", enc, after, render);
            // Plus an encoder barrier, as in_pass has: without it, draws after a kept DEPTH_WRITE ->
            // DEPTH_READ|SHADER_RESOURCE transition sampled a depth buffer the previous pass wrote with
            // different results (hzd4: ~0.04 % of pixels in every frame, against 0.001 % replay noise),
            // although the queue barrier orders them after that pass and no earlier draw of this pass
            // touches the texture. Apparently a queue barrier inside an encoder doesn't make earlier
            // encoders' writes visible to later reads in it on its own (an encoder barrier with Device
            // visibility does); not understood further. Vertex-side stages get it too (harmless where
            // Metal doesn't honour Fragment -> Vertex in an encoder; the queue barrier orders them).
            if barrier_mode() != 2 {
                crate::stats::barrier_kind("enc_in_pass_keep", MTLStages::Fragment.bits() as u64, render.bits() as u64);
                enc.barrierAfterEncoderStages_beforeEncoderStages_visibilityOptions(MTLStages::Fragment, render, MTL4VisibilityOptions::Device);
            }
        }
        if render.intersects(MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh) {
            self.geo_drawn = false;
        }
        Some((after, render))
    }

    /// The pending barrier for render work, (after, render part of before), when it orders render stages
    /// after render stages (what in_pass's `split` ends the pass for).
    fn in_pass_render(&self) -> Option<(MTLStages, MTLStages)> {
        self.view(1).filter(|(after, before)| after.intersects(Sync::RENDER) && before.intersects(Sync::RENDER)).map(|(a, b)| (a, b & Sync::RENDER))
    }

    /// The list's pending barrier, applied to the render pass it continues (Interp::adopt_carry, when
    /// no draw of the pass wrote UAVs): queue barriers for its draws; compute stages stay pending.
    /// `both`: with an encoder barrier too, as keep_in_pass has it.
    fn carry_in(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>, both: bool) {
        self.geo_recent = MTLStages::empty();
        self.recent_other = false;
        if let Some((after, before)) = self.view(1) {
            let render = before & Sync::RENDER;
            if !render.is_empty() {
                crate::passlog::ev(|| format!("q {:x} {:x}", after.0, render.0));
                barrier("carry", enc, after, render);
                if both && barrier_mode() != 2 {
                    crate::passlog::ev(|| "qe".to_string());
                    crate::stats::barrier_kind("enc_carry", MTLStages::Fragment.bits() as u64, render.bits() as u64);
                    enc.barrierAfterEncoderStages_beforeEncoderStages_visibilityOptions(MTLStages::Fragment, render, MTL4VisibilityOptions::Device);
                }
            }
            if render.intersects(MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh) {
                self.geo_drawn = false;
            }
            self.producer |= self.producer_for(before, Sync::RENDER);
            // Compute stages stay pending.
            self.taken(1, after);
        }
    }

    /// A new encoder of application work: dispatches. `access`: what the dispatch may access
    /// (M4DX_DISPATCH_OVERLAP; None: unknown).
    fn app(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>, access: Option<&DispatchAccess>) {
        crate::stats::count(crate::stats::ENCODERS, 1);
        note_encoder(enc);
        self.qcov = None;
        self.crun = None;
        if dispatch_overlap() {
            self.dov.reset();
            self.dov.add(access.unwrap_or(&DispatchAccess::any()));
        }
        self.emit(enc, Sync::COMPUTE);
        if uav_track() {
            self.uav_access |= MTLStages::Dispatch;
        }
    }

    /// More application work in an open encoder (the next dispatch of a compute encoder). A queue
    /// barrier doesn't order work earlier in the same encoder, so an encoder barrier goes with it.
    fn app_continue(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>, access: Option<&DispatchAccess>) {
        // Only when the pending barrier concerns compute work: render stages left pending for the
        // next render encoder don't order the dispatches of this one (emit leaves them pending).
        // M4DX_CONT_ANY=1: the old rule, an encoder barrier whenever any barrier is pending.
        self.crun = None;
        let compute_pending = self.pending[0].is_some();
        let mut need = Sync::full() || compute_pending || (cont_any() && self.union().is_some());
        if dispatch_overlap() && !Sync::full() && barrier_mode() == 0 && !cont_any() {
            let any = DispatchAccess::any();
            let a = access.unwrap_or(&any);
            let d = &mut self.dov;
            if compute_pending && !self.int_before.intersects(Sync::COMPUTE) && d.deferrable() {
                // Only D3D12 barriers since the last dispatch: they order the dispatches so far
                // against later ones that touch the same resources.
                d.pre = true;
                d.pre_acc = d.seg_acc.clone();
                d.pre_wr = d.seg_wr.clone();
                let t = std::mem::take(&mut d.trans);
                d.pre_trans.extend(t);
                need = false;
            }
            if !need && d.pre && d.conflict(a) {
                need = true;
            }
            crate::passlog::ev(|| format!("o {} {}", need as u8, d.pre as u8));
            if need {
                d.reset();
            }
            d.trans.clear();
            d.other = false;
            d.add(a);
        }
        if need {
            let vis = if barrier_mode() == 1 { MTL4VisibilityOptions::None } else { MTL4VisibilityOptions::Device };
            if barrier_mode() != 2 {
                // Blit too: copies share the encoder (transfer_encoder).
                crate::passlog::ev(|| format!("e {:x}", self.view(0).map_or(0, |p| p.0 .0)));
                crate::stats::barrier_kind("enc_continue", 0, 0);
                enc.barrierAfterEncoderStages_beforeEncoderStages_visibilityOptions(MTLStages::Dispatch | MTLStages::Blit, MTLStages::Dispatch, vis);
            }
        }
        self.emit(enc, Sync::COMPUTE);
        if uav_track() {
            self.uav_access |= MTLStages::Dispatch;
        }
    }

    /// Copies, UAV clears and resolves: synchronised on both sides, like M4DX's own passes.
    /// D3D12 requires barriers around them too, but applications (our own tests among them) copy
    /// and then use the data without one, and drivers tolerate it. They aren't the hot path.
    fn transfer(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>) {
        self.internal(enc);
    }

    /// `transfer` for a copy following other work in the same compute encoder.
    /// `acc`: what the copy accesses (CopyAccess::default() when unknown or not a plain copy).
    fn transfer_continue(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>, acc: &CopyAccess) {
        if dispatch_overlap() {
            self.dov.unknown();
        }
        if self.copy_follows(enc, acc) {
            crate::passlog::ev(|| "tes".to_string());
            crate::stats::barrier_kind("relax_c", 0, 0);
        } else if barrier_mode() != 2 {
            let vis = if barrier_mode() == 1 { MTL4VisibilityOptions::None } else { MTL4VisibilityOptions::Device };
            let stages = MTLStages::Dispatch | MTLStages::Blit;
            crate::passlog::ev(|| "te".to_string());
            crate::stats::barrier_kind("enc_transfer_cont", stages.bits() as u64, stages.bits() as u64);
            enc.barrierAfterEncoderStages_beforeEncoderStages_visibilityOptions(stages, stages, vis);
        }
        if self.qbar(enc, MTLStages::All, MTLStages::All) {
            crate::passlog::ev(|| "tq".to_string());
            barrier("transfer_cont", enc, MTLStages::All, MTLStages::All);
        } else {
            crate::passlog::ev(|| "tqs".to_string());
        }
        self.pending_all();
    }

    /// A render pass writing `attachments` (texture handles).
    fn pass(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>, attachments: &[u64]) {
        if attachments.iter().any(|a| *a != 0 && self.attachments.contains(a)) {
            // Narrow: only render passes wrote them (copies and M4DX's own passes clear the list), and
            // attachment loads and stores belong to the fragment stage (bench/ovbarrier.m, RT reuse).
            if narrow_stages() {
                self.need(MTLStages::Fragment, MTLStages::Fragment);
            } else {
                self.need(MTLStages::All, MTLStages::All);
            }
        }
        crate::stats::count(crate::stats::ENCODERS, 1);
        note_encoder(enc);
        let q = self.emit(enc, Sync::RENDER);
        // M4DX_BARRIER_RELAX=f: the pass's fragment work waits for all earlier fragment work (rt_fence).
        self.rtf = q.filter(|(a, b)| a.contains(MTLStages::Fragment) && b.contains(MTLStages::Fragment) && relax(RELAX_F)).map(|_| attachments.iter().copied().filter(|a| *a != 0).collect());
        self.geo_recent = MTLStages::empty();
        self.recent_other = false;
        for a in attachments {
            if *a != 0 && !self.attachments.contains(a) {
                self.attachments.push(*a);
            }
        }
    }

    /// M4DX's own work: waits for everything before it; everything after it waits for it.
    fn internal(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>) {
        crate::passlog::ev(|| "I".to_string());
        if dispatch_overlap() {
            self.dov.unknown();
        }
        full_barrier(enc);
        self.qcov_all(enc);
        self.crun = None;
        self.pending_all();
    }
}

/// (colour slots the pass attaches: bound and declared by the pipeline, slots the pipeline declares
/// with nothing bound). Without a pipeline every bound slot is attached.
fn color_masks(rts: Option<&wire::m4dx_cmd_set_render_targets>, p: Option<&crate::pipeline::Pipeline>) -> (u8, u8) {
    let mut bound = 0u8;
    if let Some(r) = rts {
        for i in 0..r.count.min(8) as usize {
            if r.rt[i].texture != 0 && unsafe { handles::texture(r.rt[i].texture) }.is_some() {
                bound |= 1 << i;
            }
        }
    }
    let Some(p) = p else { return (bound, 0) };
    let declared = (0..8).fold(0u8, |m, i| if p.rt_formats[i] != 0 { m | 1 << i } else { m });
    (bound & declared, declared & !bound)
}

/// The colour attachments a pass for this pipeline and these render targets has (Interp::pass_mask).
fn pass_key(rts: Option<&wire::m4dx_cmd_set_render_targets>, p: Option<&crate::pipeline::Pipeline>) -> u16 {
    let (mask, placeholders) = color_masks(rts, p);
    mask as u16 | (placeholders as u16) << 8
}

/// Texture handles a render pass with these render targets writes.
fn attachments(rts: Option<&wire::m4dx_cmd_set_render_targets>) -> Vec<u64> {
    let Some(r) = rts else { return Vec::new() };
    let mut v: Vec<u64> = r.rt[..r.count.min(8) as usize].iter().map(|v| v.texture).collect();
    if r.has_depth != 0 {
        v.push(r.depth.texture);
    }
    v
}

/// Metal stages that access a resource in a D3D12_RESOURCE_STATES state. Vertex work runs in the
/// object and mesh stages for emulated (GS/tessellation) pipelines; copies may be kernels.
fn state_stages(state: u32) -> MTLStages {
    let geometry = MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh;
    let shaders = geometry | MTLStages::Fragment | MTLStages::Dispatch;
    let copy = MTLStages::Blit | MTLStages::Dispatch | MTLStages::Fragment;
    if state == 0 {
        return MTLStages::All; // COMMON / PRESENT
    }
    let mut s = MTLStages::empty();
    let mut rest = state;
    let mut take = |bits: u32, st: MTLStages| {
        if state & bits != 0 {
            s |= st;
            rest &= !bits;
        }
    };
    take(0x1, shaders); // VERTEX_AND_CONSTANT_BUFFER
    take(0x2, geometry); // INDEX_BUFFER
    take(0x4, MTLStages::Fragment); // RENDER_TARGET
    take(0x8, shaders); // UNORDERED_ACCESS
    take(0x30, MTLStages::Fragment); // DEPTH_WRITE, DEPTH_READ
    take(0x40, geometry | MTLStages::Dispatch); // NON_PIXEL_SHADER_RESOURCE
    take(0x80, MTLStages::Fragment); // PIXEL_SHADER_RESOURCE
    take(0x100, geometry | MTLStages::Dispatch); // STREAM_OUT (GS emulation, so_update)
    take(0x200, shaders | MTLStages::Blit); // INDIRECT_ARGUMENT / PREDICATION
    take(0xc00, copy); // COPY_DEST, COPY_SOURCE
    take(0x3000, copy); // RESOLVE_DEST, RESOLVE_SOURCE
    if rest != 0 { MTLStages::All } else { s }
}

/// Under narrow barrier stages, the stages a transition into `state` makes wait at once: those of its
/// states other than NON_PIXEL_SHADER_RESOURCE and UNORDERED_ACCESS. Its other geometry stages wait only
/// in draws whose vertex-side shaders access SRVs or UAVs (Sync::barrier's `defer`, Sync::draw).
fn strict_stages(state: u32) -> MTLStages {
    let other = state & !0x48;
    if other == 0 { MTLStages::empty() } else { state_stages(other) }
}

/// Reference-interpreter sync: wait for everything earlier on the queue (one per encoder).
pub fn full_barrier(enc: &ProtocolObject<dyn MTL4CommandEncoder>) {
    crate::stats::count(crate::stats::ENCODERS, 1);
    note_encoder(enc);
    barrier("full_barrier", enc, MTLStages::All, MTLStages::All);
}

/// M4DX_DISPATCH_OVERLAP=1: encoder barriers between dispatches only where they may conflict
/// (DispatchDeps). Off by default.
pub(crate) fn dispatch_overlap() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_DISPATCH_OVERLAP").is_ok_and(|v| v == "1"))
}

/// What a dispatch with pipeline `p` may access through the bound compute root arguments
/// (M4DX_DISPATCH_OVERLAP): its UAVs (all written if the shader writes any UAV) and SRVs.
fn dispatch_access(p: &crate::pipeline::ComputePipeline, root: &RootState) -> DispatchAccess {
    let (hash, data) = root.sig.as_ref().map_or((0, &[][..]), |s| (s.ir.1, &root.data[..]));
    let mut acc = Vec::new();
    crate::uavres::resolve(&p.uav, hash, data, &mut acc);
    let wr = if p.uav.writes { acc.clone() } else { Vec::new() };
    crate::uavres::resolve(&p.srv, hash, data, &mut acc);
    DispatchAccess { acc, wr }
}

/// M4DX_CONT_ANY=1: an encoder barrier before the next dispatch whenever any barrier is pending.
fn cont_any() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_CONT_ANY").is_ok_and(|v| v == "1"))
}

/// Narrow barrier stages (default; `M4DX_BARRIER_STAGES=narrow` is accepted too): geometry-stage
/// waits for SRV and UAV states only where a draw's vertex-side shaders access SRVs or UAVs
/// (Sync::barrier, Sync::draw). `M4DX_BARRIER_STAGES=full` (or `=0`): the previous behaviour.
fn narrow_stages() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| !std::env::var("M4DX_BARRIER_STAGES").is_ok_and(|v| v == "full" || v == "0"))
}

/// M4DX_INPASS_SPLIT=1: a barrier recorded inside an open render pass that orders render stages after
/// render stages ends the pass when a draw of it may have written UAVs (Sync::in_pass `split`), instead of
/// relying on in-pass barriers to order UAV accesses of different pixels; after draws that only read UAVs,
/// the first later draw of the pass that may write UAVs ends it (Interp::inpass_war). Off: main's encoding
/// exactly.
fn inpass_split() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    test_switches() || joined_with("M4DX_INPASS_SPLIT").unwrap_or_else(|| *V.get_or_init(|| std::env::var("M4DX_INPASS_SPLIT").map_or(true, |v| v.trim() != "0")))
}

/// M4DX_PASS_KEEP=1 (the default): a resource transition recorded while a render pass is open, that no draw
/// of the pass can depend on inside it (Interp::keep_ok), no longer ends the pass when it makes
/// vertex-side work wait for earlier fragment work (Sync::keep_in_pass); and a list of only state, barriers
/// and discards passes the open pass on (encode_stream_carry). `=b`: only the barrier rule; `=l` (the
/// default before 2026-12-12): only the list rule; `=0`: neither, the encoding before #297.
fn pass_keep() -> bool {
    pass_keep_mode() & 1 != 0
}

fn pass_keep_list() -> bool {
    pass_keep_mode() & 2 != 0
}

/// M4DX_CLEAR_FOLD (opt-in, research/clear_fold.md): fewer clear-only render passes. `b`: pending clears
/// that no pass takes over as its load action are encoded batched (flush_clears): the consecutive slices of
/// one view (the PE side expands an array RTV's clear into one clear per slice) as one layered pass, other
/// views of one size as the attachments of one pass. `l`: clears still pending at the end of a list go on to
/// the next list of the call (queue mode, with a SyncTail), where its first pass can take them over (the
/// G-buffer clears UE4 records in the list before the G-buffer pass's). `1` (the default, also when unset): both.
/// `0`: off, the encoding before #299 exactly.
fn clear_fold_mode() -> u8 {
    static V: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *V.get_or_init(|| match std::env::var("M4DX_CLEAR_FOLD").as_deref().map(str::trim) {
        Ok("1") | Ok("bl") | Ok("lb") => 3,
        Ok("b") => 1,
        Ok("l") => 2,
        Ok("0") => 0,
        // Unset (or anything else): `1`, the default since 2026-12-10 (M2 Pro: Hellblade +6.4 %, Returnal +13 % fps).
        _ => 3,
    } * defer_clears() as u8)
}

/// M4DX_COPY_TAIL (on since 2026-12-26; `=0` for comparison): a copy, UAV clear or another pass of M4DX's own at the
/// end of a list doesn't drop what the list hands on (SyncTail, Sync::tail). M4DX makes everything later wait for such
/// a pass, but only within the list (SyncTail leaves its own waits out), and forgot what that wait covered: barriers
/// recorded before it, render targets written, deferred geometry waits and UAV accesses (HeldTail). The encoding inside
/// a list stays the same.
fn copy_tail() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    test_switches() || joined_with("M4DX_COPY_TAIL").unwrap_or_else(|| *V.get_or_init(|| std::env::var("M4DX_COPY_TAIL").map_or(true, |v| v.trim() != "0")))
}

fn clear_batch() -> bool {
    clear_fold_mode() & 1 != 0
}

fn clear_carry() -> bool {
    clear_fold_mode() & 2 != 0
}

fn pass_keep_mode() -> u8 {
    static V: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *V.get_or_init(|| match std::env::var("M4DX_PASS_KEEP").as_deref().map(str::trim) {
        Ok("1") => 3,
        Ok("b") => 1,
        Ok("0") => 0,
        Ok("l") => 2,
        // Unset (or anything else): `1`, the default since 2026-12-12 (M2 Pro Hellblade -0.15 ms GPU, +2.5 % fps on
        // top of `l`; passbench: in-pass barriers cost nothing on Apple8, a D32S8 split about 89 us).
        _ => 3,
    })
}

/// Interp::keep_ok's rule on the states of a transition `before` -> `after` of a resource that is not an
/// attachment of the open pass; `pass_uav`: a draw of the pass may have written UAVs.
fn keep_states(before: u32, after: u32, pass_uav: bool) -> bool {
    before != 0 && after != 0 && (before | after) & 0x100 == 0 && (before & 0x8 == 0 || !pass_uav)
}

fn war_or(a: Option<(MTLStages, MTLStages)>, b: (MTLStages, MTLStages)) -> (MTLStages, MTLStages) {
    a.map_or(b, |(x, y)| (x | b.0, y | b.1))
}

/// M4DX_UAV_IN_PASS=0: a UAV barrier inside a render pass ends it whenever vertex-side work would wait
/// (the rule before `hold_uav`).
fn uav_in_pass() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| !std::env::var("M4DX_UAV_IN_PASS").is_ok_and(|v| v == "0"))
}

/// M4DX_LIST_CARRY (queue mode, on by default since 2026-12-06; `=0` turns it off): a list starts from the
/// barrier state the previous list of the same ExecuteCommandLists call ended with (Sync::adopt_tail)
/// instead of assuming every stage was touched. Only lists encoded together in queue mode hand a state on
/// (`submit_now`'s `one_cb`), so it changes nothing with M4DX_ENCODE_ASYNC=0.
fn list_carry() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| !std::env::var("M4DX_LIST_CARRY").is_ok_and(|v| v.trim() == "0"))
}

/// M4DX_COPY_NARROW=1 (queue mode): a copy whose source and destination are in copy states by the
/// call's barriers (Sync::copy_known) waits only for those barriers and earlier copies (Sync::copy),
/// not for everything; later work waits only for the copy's own stage, not for everything before it.
fn copy_narrow() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_COPY_NARROW").is_ok_and(|v| v == "1"))
}

/// M4DX_BARRIER_RELAX (default on; `0` off; research/barrier_relax.md): drop barriers that order nothing new.
/// Unset or `1` = all of them, or letters: `q` no queue barrier in an open compute encoder whose earlier queue barriers already
/// waited for those stages of earlier encoders (Sync::qbar); `c` no encoder barrier between copies of one
/// compute encoder that touch different resources / subresources / buffer ranges (Sync::transfer_continue);
/// `f` no render-target-order wait for an attachment whose writer a later pass's start barrier and producer
/// already ordered (Sync::rt_fence). Only in the default barrier mode.
fn relax(bit: u8) -> bool {
    static V: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    let v = *V.get_or_init(|| {
        // Default on (2026-12-11, M2 Pro live A/B); `0` = main's old encoding, letters pick a subset.
        let s = std::env::var("M4DX_BARRIER_RELAX").unwrap_or_else(|_| "1".into());
        let s = s.trim();
        if s == "1" || s.is_empty() {
            return RELAX_Q | RELAX_C | RELAX_F;
        }
        s.chars().fold(0, |m, c| match c {
            'q' => m | RELAX_Q,
            'c' => m | RELAX_C,
            'f' => m | RELAX_F,
            _ => m,
        })
    });
    v & bit != 0 && barrier_mode() == 0 && !list_sync_full()
}

/// M4DX_SYNC_CHAIN (on since 2026-12-26; `=0` for comparison): a transition also waits for what the resource's
/// transitions before it waited for, where no work has taken that wait yet (Unmet).
fn sync_chain() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    test_switches() || joined_with("M4DX_SYNC_CHAIN").unwrap_or_else(|| *V.get_or_init(|| std::env::var("M4DX_SYNC_CHAIN").map_or(true, |v| v.trim() != "0")))
}

/// Draws after a transition to `after` may write the resource from their shaders or as stream output. COMMON: a buffer is
/// promoted from it to any state, UNORDERED_ACCESS too, without another barrier.
fn uav_writable(after: u32) -> bool {
    after == 0 || after & (0x8 | 0x100) != 0
}

/// M4DX_PASS_WAR (on since 2026-12-26; `=0` for comparison): ends a render pass where one of its draws may write as a
/// UAV what an earlier one reads (a pass continued from the previous list, or vertex shaders on both sides), and where
/// one may read in the vertex shader what an earlier one wrote (after more than one transition, or some lists later).
/// Incomplete on its own: a pass whose draws already wrote UAVs is left to M4DX_INPASS_SPLIT=1, which ends it at the
/// barrier. Use the two together only.
fn pass_war() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    test_switches() || joined_with("M4DX_PASS_WAR").unwrap_or_else(|| *V.get_or_init(|| std::env::var("M4DX_PASS_WAR").map_or(true, |v| v.trim() != "0")))
}

/// Unmet entries kept at most (Sync::note_unmet).
const UNMET_MAX: usize = 256;

/// The unit tests run with the shipped defaults; one that tests the four sync switches together (M4DX_COPY_TAIL,
/// M4DX_SYNC_CHAIN, M4DX_PASS_WAR, M4DX_INPASS_SPLIT) turns them on for its own thread (`Switches`).
#[cfg(test)]
fn test_switches() -> bool {
    ALL_SWITCHES.get()
}
#[cfg(not(test))]
#[inline(always)]
fn test_switches() -> bool {
    false
}

#[cfg(test)]
thread_local! {
    static ALL_SWITCHES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
thread_local! {
    static JOINED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static JOIN_WITHOUT: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") };
    static JOINED_AUTO: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Render passes that went on with an ExecuteIndirect, and timestamps held in an open pass, on this thread.
    static JOINS: std::cell::Cell<(u32, u32)> = const { std::cell::Cell::new((0, 0)) };
}

/// M4DX_TS_MERGE=pass and M4DX_EI_CARRY=1 (or =auto, `Joined::auto`) with the switches of JOIN_NEEDS and no others, for what this thread encodes while it lives.
#[cfg(test)]
struct Joined;

/// The wait fixes are on unless their variable is 0. While a `Joined` lives on this thread, its list decides instead.
#[cfg(test)]
fn joined_with(name: &str) -> Option<bool> {
    JOINED.get().then(|| JOIN_WITHOUT.get() != name && JOIN_NEEDS.iter().any(|n| n.0 == name))
}
#[cfg(not(test))]
#[inline(always)]
fn joined_with(_: &str) -> Option<bool> {
    None
}

#[cfg(test)]
impl Joined {
    fn on() -> Joined {
        Joined::without("")
    }

    /// One switch of the list left out.
    fn without(name: &'static str) -> Joined {
        JOINED.set(true);
        JOIN_WITHOUT.set(name);
        JOINS.set((0, 0));
        Joined
    }

    /// M4DX_TS_MERGE=auto instead, without M4DX_EI_CARRY.
    fn auto() -> Joined {
        JOINED_AUTO.set(true);
        Joined::on()
    }
}

#[cfg(test)]
impl Drop for Joined {
    fn drop(&mut self) {
        JOINED.set(false);
        JOINED_AUTO.set(false);
    }
}

/// The four switches on, for what this thread encodes while it lives.
#[cfg(test)]
struct Switches;

#[cfg(test)]
impl Switches {
    fn on() -> Switches {
        ALL_SWITCHES.set(true);
        Switches
    }
}

#[cfg(test)]
impl Drop for Switches {
    fn drop(&mut self) {
        ALL_SWITCHES.set(false);
    }
}

const RELAX_Q: u8 = 1;
const RELAX_C: u8 = 2;
const RELAX_F: u8 = 4;

/// M4DX_BARRIER_RELAX=c: what one copy reads (`src`) and writes (`dst`): (resource handle, first, end), first..end
/// a byte range of a buffer or a subresource key range of a texture (CopyAccess::sub); handle 0: unknown.
#[derive(Clone, Copy, Default)]
pub(crate) struct CopyAccess {
    src: (u64, u64, u64),
    dst: (u64, u64, u64),
}

impl CopyAccess {
    const WHOLE: (u64, u64) = (0, u64::MAX);

    /// Handles only (copy_known's arguments), whole resources.
    fn handles(src: u64, dst: u64) -> CopyAccess {
        CopyAccess { src: (src, Self::WHOLE.0, Self::WHOLE.1), dst: (dst, Self::WHOLE.0, Self::WHOLE.1) }
    }

    /// One texture subresource (mip, array slice, plane) as a key range.
    fn sub(tex: u64, mip: u32, slice: u32, plane: u32) -> (u64, u64, u64) {
        let k = (plane as u64) << 48 | (slice as u64) << 16 | mip as u64;
        (tex, k, k + 1)
    }

    /// A byte range of a buffer (the whole buffer if it would overflow).
    fn range(buf: u64, offset: u64, len: u64) -> (u64, u64, u64) {
        match offset.checked_add(len.max(1)) {
            Some(end) => (buf, offset, end),
            None => (buf, Self::WHOLE.0, Self::WHOLE.1),
        }
    }

    fn known(&self) -> bool {
        self.src.0 != 0 && self.dst.0 != 0
    }

    fn overlap(a: (u64, u64, u64), b: (u64, u64, u64)) -> bool {
        a.0 == b.0 && a.1 < b.2 && b.1 < a.2
    }

    /// `self` must be ordered after `earlier`: one writes what the other reads or writes.
    fn conflicts(&self, earlier: &CopyAccess) -> bool {
        Self::overlap(self.dst, earlier.dst) || Self::overlap(self.dst, earlier.src) || Self::overlap(self.src, earlier.dst)
    }
}

/// M4DX_PRODUCER_NARROW (queue mode, on by default since 2026-12-06; `=0` turns it off): an encoder that took part of a pending barrier passes it on
/// only to later encoders of its own kind; the other kind's part stays pending for the next encoder
/// of that kind (Sync::emit), so a dispatch after a render pass that waited for a barrier no longer
/// waits for that pass (and the reverse) unless the barrier's own 'after' stages say so.
fn producer_narrow() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| !std::env::var("M4DX_PRODUCER_NARROW").is_ok_and(|v| v.trim() == "0"))
}

/// Any of the queue-mode carries is on, with the default barrier modes: the lists of one call are
/// encoded in order on the queue thread and hand their barrier state on (SyncTail).
pub(crate) fn tail_wanted() -> bool {
    (list_carry() || copy_narrow() || producer_narrow()) && barrier_mode() == 0 && !list_sync_full()
}

/// M4DX_RR_NARROW: per-resource deferred geometry waits kept at most (Sync::geo_res).
const RR_MAX: usize = 64;

/// M4DX_READ_NOOP: read-only to read-only transitions that order nothing record no barrier
/// (Sync::barrier, Sync::read_noop_skips). On by default since 2026-12-08 (M2 Pro Hellblade +6.9 %);
/// `M4DX_READ_NOOP=0` turns it off.
fn read_noop() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_READ_NOOP").map_or(true, |v| v.trim() != "0"))
}

/// M4DX_UAV_FULL=1: UAV barriers are full barriers (the old behaviour).
fn uav_full() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_UAV_FULL").is_ok_and(|v| v == "1"))
}

/// M4DX_UAV_TRACK: UAV barriers wait only for the shader stages that bound UAVs since the last one
/// (Sync::uav_access). `=1` on, `=0` off; unset (or anything else): on in queue mode (the default since
/// 2026-12-06), off in the other M4DX_ENCODE_ASYNC modes, so M4DX_ENCODE_ASYNC=0 keeps the old path.
fn uav_track() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| match std::env::var("M4DX_UAV_TRACK").as_deref().map(str::trim) {
        Ok("1") => true,
        Ok("0") => false,
        _ => crate::encode_pool::deferred_submit(),
    })
}

/// `M4DX_FORWARD_ORDER=0` (default on): a queue's shared-event fence Signal no longer signals the fence values this
/// queue still has to forward on the GPU first (M4DX_GPU_EVENT; `Queue::signal_gpu`). Read once.
fn forward_order() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| !std::env::var("M4DX_FORWARD_ORDER").is_ok_and(|v| v.trim() == "0"))
}

/// M4DX_LIST_SYNC=1: every command list waits for all earlier work (no per-call barrier).
/// `M4DX_ECL_IDLE=0`: the ExecuteCommandLists barrier even when the queue is idle (the old path).
/// M4DX_WAIT_CHECK: queue Waits encoded on the GPU whose probe hasn't fired yet, by id.
struct Outstanding {
    t: std::time::Instant,
    value: u64,
    kind: u8,
    event: Mtl<ProtocolObject<dyn MTLSharedEvent>>,
    warned: bool,
}
static WAIT_ID: AtomicU64 = AtomicU64::new(0);
static OUTSTANDING: Mutex<Option<std::collections::HashMap<u64, Outstanding>>> = Mutex::new(None);

/// M4DX_WAIT_CHECK: every 250 ms, logs each queue Wait that has been outstanding on the GPU for 3 s (Metal 4 drops
/// it at ~4 s); every 10 s a census: outstanding waits by kind and the oldest, live fences (one MTLSharedEvent
/// each), waits encoded so far.
fn wait_watchdog() {
    let mut last = std::time::Instant::now();
    loop {
        std::thread::sleep(std::time::Duration::from_millis(250));
        let mut g = OUTSTANDING.lock().unwrap_or_else(|e| e.into_inner());
        let Some(w) = g.as_mut() else { continue };
        let mut by_kind = [0u64; 3];
        let mut oldest = 0f64;
        for o in w.values_mut() {
            let ms = o.t.elapsed().as_secs_f64() * 1e3;
            by_kind[o.kind as usize] += 1;
            oldest = oldest.max(ms);
            if ms > 3000.0 && !o.warned {
                o.warned = true;
                eprintln!(
                    "m4dx: wait check: a queue Wait for value {} ({} when encoded) has been outstanding on the GPU for {ms:.0} ms, fence at {} (Metal 4 drops it at ~4 s)",
                    o.value,
                    ["reached", "GPU-promised", "unpromised"][o.kind as usize],
                    o.event.signaledValue()
                );
            }
        }
        if last.elapsed() >= std::time::Duration::from_secs(10) {
            last = std::time::Instant::now();
            eprintln!(
                "m4dx: wait check: outstanding queue waits {} (reached {}, GPU-promised {}, unpromised {}), oldest {oldest:.0} ms; live fences {}; waits checked {}",
                w.len(),
                by_kind[0],
                by_kind[1],
                by_kind[2],
                crate::device::FENCES_LIVE.load(Relaxed),
                WAIT_ID.load(Relaxed)
            );
        }
    }
}

/// `M4DX_WAIT_CHECK=1` (diagnostic, default off): `Queue::wait_check` after every queue Wait. Read once.
pub(crate) fn wait_check() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_WAIT_CHECK").is_ok_and(|v| !v.is_empty() && v != "0"))
}

/// M4DX_ENC_FOLD: fewer MTL4 compute-encoder boundaries, each 10-20 µs of GPU time on Apple8 and 3-7 µs on
/// the M5 Max (research/m3vm4_sync.md, research/fix_encfold.md). The ExecuteCommandLists barrier encoder stays
/// open for the call's first list (ecl_open), and CopyTextureRegion's plain copies and ClearUnorderedAccessView
/// continue the open compute encoder with an encoder barrier plus their full queue barrier (copy_encoder /
/// transfer_continue), as buffer copies and consecutive dispatches already do, instead of ending it and
/// opening one of their own. Only with the default barrier mode. On by default (NOTES.md, 2026-12-07);
/// `M4DX_ENC_FOLD=0` restores the old path (every such copy, clear and list in an encoder of its own).
pub(crate) fn enc_fold() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| !std::env::var("M4DX_ENC_FOLD").is_ok_and(|v| v.trim() == "0") && barrier_mode() == 0)
}

fn ecl_idle_skip() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| !std::env::var("M4DX_ECL_IDLE").is_ok_and(|v| v == "0"))
}

fn list_sync_full() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_LIST_SYNC").is_ok_and(|v| v == "1"))
}

/// M4DX_BARRIERS: 0 full (default: barriers where Sync needs them), 1 novis, 2 none, 3 always (a full
/// barrier before every encoder, as before P5).
fn barrier_mode() -> u8 {
    #[cfg(test)]
    if TEST_SERIAL.load(Relaxed) {
        return 3;
    }
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("M4DX_BARRIERS").as_deref() {
        Ok("none") => 2,
        Ok("novis") => 1,
        Ok("always") => 3,
        _ => 0,
    })
}

/// A queue barrier. Measurement switch M4DX_BARRIERS: `full` (default), `novis` (same ordering, no
/// cache flush/invalidate), `none` (no barriers: wrong results, upper bound of what sync costs).
fn barrier(kind: &'static str, enc: &ProtocolObject<dyn MTL4CommandEncoder>, after: MTLStages, before: MTLStages) {
    if barrier_mode() != 2 {
        crate::stats::barrier_kind(kind, after.bits() as u64, before.bits() as u64);
    }
    match barrier_mode() {
        2 => {}
        1 => {
            crate::stats::count(crate::stats::BARRIERS, 1);
            enc.barrierAfterQueueStages_beforeStages_visibilityOptions(after, before, MTL4VisibilityOptions::None)
        }
        _ => {
            crate::stats::count(crate::stats::BARRIERS, 1);
            enc.barrierAfterQueueStages_beforeStages_visibilityOptions(after, before, MTL4VisibilityOptions::Device)
        }
    }
}

/// The depth clear value for a Metal clear load action. Depth16Unorm: Metal's clear load action
/// converts the value to 16-bit UNORM by truncating (observed: a clear of 1/64 + 2^-16 tested as
/// 1024/65535, not 1025), where D3D, and a depth written by a draw, rounds to nearest
/// (vkd3d-proton test_depth_bias_formats, D16 with no bias). The value passed is the nearest
/// UNORM step plus a quarter step, which gives that step under either rule.
fn clear_depth_value(format: MTLPixelFormat, depth: f32) -> f64 {
    let d = (depth as f64).clamp(0.0, 1.0);
    if format == MTLPixelFormat::Depth16Unorm {
        const MAX: f64 = 65535.0;
        return (((d * MAX).round() + 0.25) / MAX).min(1.0);
    }
    depth as f64
}

/// Metal restarts strips at the all-ones value of the index type; D3D12 at the PSO's IBStripCutValue
/// (0xFFFF also cuts 32-bit indices on native drivers, 0xFFFFFFFF and DISABLED never cut 16-bit
/// ones: vkd3d-proton test_primitive_restart). When they differ for a strip draw, the index_cut
/// kernel mode (bit 0: 32-bit source, bit 1: 0xFFFF cuts) that makes them agree. A 32-bit
/// 0xFFFFFFFF index with the cut DISABLED still cuts (it can't name a real vertex anyway).
fn strip_cut_rewrite(it: &Interp, ib: &wire::m4dx_cmd_set_index_buffer) -> Option<u32> {
    if !matches!(it.topology, 3 | 5) {
        return None;
    }
    let p = it.pipeline.as_ref().filter(|p| p.emu.is_none())?;
    match (index_is_32(ib.format), p.strip_cut) {
        (false, 1) | (true, 0) | (true, 2) => None,
        (false, _) => Some(0),
        (true, _) => Some(3),
    }
}

/// Whether an index buffer format (DXGI) is 32-bit. DXGI_FORMAT_UNKNOWN is invalid but works as
/// R16_UINT on native drivers (vkd3d-proton's index_buffer_edge_case tests).
fn index_is_32(format: u32) -> bool {
    format == 42 // DXGI_FORMAT_R32_UINT
}

#[cfg(test)]
#[path = "tail_tests.rs"]
mod tail_tests;

/// A render target that is sampled while bound (M4DX_RT_COMPRESS).
#[cfg(test)]
#[path = "rtc_tests.rs"]
mod rtc_tests;

/// sync_fuzz.rs: M4DX_BARRIERS=always for now.
#[cfg(test)]
static TEST_SERIAL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
#[path = "sync_fuzz.rs"]
mod sync_fuzz;

#[cfg(test)]
#[path = "draw_tests.rs"]
mod draw_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(op: u32) -> Vec<u8> {
        let size = size_of::<wire::m4dx_cmd_header>() + 8;
        let mut v = vec![0u8; size];
        let h = wire::m4dx_cmd_header { op: op as _, flags: 0, size: size as _ };
        unsafe { std::ptr::write_unaligned(v.as_mut_ptr() as *mut wire::m4dx_cmd_header, h) };
        v
    }

    fn list(ops: &[u32]) -> Vec<u8> {
        ops.iter().flat_map(|&o| rec(o)).collect()
    }

    /// Viewports and scissor rects are set again after either record, and on a new encoder.
    #[test]
    fn views_are_stale_after_a_record() {
        let mut it = Interp::default();
        assert!(!it.rshadow.views);
        it.rshadow.views = true;
        it.record_viewports(unsafe { std::mem::zeroed() });
        assert!(!it.rshadow.views && it.viewports.is_some());
        it.rshadow.views = true;
        it.record_scissors(unsafe { std::mem::zeroed() });
        assert!(!it.rshadow.views && it.scissors.is_some());
        assert!(!RenderShadow::default().views);
    }

    /// SET_VERTEX_BUFFERS sets exactly the slots of the record, never past the end, and refuses a short record.
    #[test]
    fn vertex_buffer_records() {
        let mut c: wire::m4dx_cmd_set_vertex_buffers = unsafe { std::mem::zeroed() };
        for i in 0..32 {
            c.vb[i].gpu_va = 100 + i as u64;
            c.vb[i].stride = i as u32;
            c.vb[i].size = (i != 4) as u32; // view 4 is a null view
        }
        let run = |start: u32, count: u32, cut: usize| {
            let mut c = c;
            (c.start, c.count) = (start, count);
            let rec = unsafe { std::slice::from_raw_parts(&c as *const _ as *const u8, size_of_val(&c) - cut) };
            let mut vbs: [wire::m4dx_vertex_buffer_view; 32] = unsafe { std::mem::zeroed() };
            vbs.iter_mut().for_each(|v| v.gpu_va = 7);
            set_vertex_buffers(&mut vbs, rec).map(|_| vbs.map(|v| (v.gpu_va, v.stride)))
        };
        for (start, count) in [(0, 0), (0, 1), (3, 5), (30, 5), (0, 32), (0, 99), (31, 1), (32, 1), (u32::MAX, 2)] {
            let v = run(start, count, 0).unwrap();
            for (slot, got) in v.iter().enumerate() {
                let i = slot as i64 - start as i64;
                let want = if i >= 0 && i < count.min(32) as i64 { (if i == 4 { 0 } else { 100 + i as u64 }, i as u32) } else { (7, 0) };
                assert_eq!(*got, want, "start {start} count {count} slot {slot}");
            }
        }
        assert!(run(0, 1, 1).is_err());
    }

    fn bytes<T>(v: &T) -> &[u8] {
        unsafe { std::slice::from_raw_parts(v as *const T as *const u8, size_of::<T>()) }
    }

    /// A record with its header filled in.
    macro_rules! cmd {
        ($t:ident, $op:expr, $($f:ident: $v:expr),*) => {{
            let mut c: wire::$t = unsafe { std::mem::zeroed() };
            c.h = wire::m4dx_cmd_header { op: $op as _, flags: 0, size: size_of::<wire::$t>() as _ };
            $(c.$f = $v;)*
            bytes(&c).to_vec()
        }};
    }

    thread_local! {
        /// (address, size) of the index buffer of each indexed indirect draw this thread encoded.
        pub(super) static INDEX_BUFFERS: std::cell::RefCell<Vec<(u64, u32)>> = const { std::cell::RefCell::new(Vec::new()) };
        /// (slot, address, stride) of each write that reached Metal's argument table on this thread.
        pub(super) static TABLE_WRITES: std::cell::RefCell<Vec<(usize, u64, u64)>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    #[test]
    fn dropped_draws_are_logged_once_per_pipeline() {
        assert!(first_drop([0xd0, 1]) && first_drop([0xd0, 2]));
        assert!(!first_drop([0xd0, 1]) && !first_drop([0xd0, 2]));
    }

    /// The root arguments of each emulated indirect draw (written on the queue's thread).
    pub(super) static EMU_ROOTS: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

    #[test]
    fn indirect_root_patches() {
        let mut data: Vec<u8> = (0..24).collect();
        let args: Vec<u8> = (100..132).collect(); // padded to 16 bytes
        let p = [(0, 1, 2), (2, 5, 1)];
        patch_root(&mut data, &args, &p);
        assert_eq!(data, [0, 1, 2, 3, 104, 105, 106, 107, 108, 109, 110, 111, 12, 13, 14, 15, 16, 17, 18, 19, 120, 121, 122, 123]);
        zero_root(&mut data, &p);
        assert_eq!(data, [0, 1, 2, 3, 0, 0, 0, 0, 0, 0, 0, 0, 12, 13, 14, 15, 16, 17, 18, 19, 0, 0, 0, 0]);
    }

    /// What the next four tests draw with: encoded only, nothing is committed.
    struct Rig {
        dev: Arc<Device>,
        ctx: EncodeContext,
        n: u64,
        pipeline: u64,
        buffer: u64,
        va: u64,
    }

    impl Rig {
        fn new() -> Rig {
            let dev = Arc::new(Device::create().expect("Metal device"));
            // Two attributes, from vertex-buffer slots 0 and 1.
            let src = "#include <metal_stdlib>\nusing namespace metal;\nstruct I { float4 a [[attribute(0)]]; float4 b [[attribute(1)]]; };\n\
                       vertex float4 vs(I i [[stage_in]]) { return i.a + i.b; }\n";
            let lib = dev.mtl.newLibraryWithSource_options_error(&objc2_foundation::NSString::from_str(src), None).unwrap();
            let vd = MTLVertexDescriptor::new();
            for i in 0..2 {
                unsafe {
                    let a = vd.attributes().objectAtIndexedSubscript(i);
                    a.setFormat(MTLVertexFormat::Float4);
                    a.setBufferIndex(VERTEX_BUFFER_BASE + i);
                    vd.layouts().objectAtIndexedSubscript(VERTEX_BUFFER_BASE + i).setStride(MTLBufferLayoutStrideDynamic);
                }
            }
            let d = MTLRenderPipelineDescriptor::new();
            d.setVertexFunction(lib.newFunctionWithName(&objc2_foundation::NSString::from_str("vs")).as_deref());
            d.setVertexDescriptor(Some(&vd));
            let state = dev.mtl.newRenderPipelineStateWithDescriptor_error(&d).unwrap();
            let p = Pipeline {
                device: dev.clone(),
                state: crate::pso_defer::Lazy::ready(state),
                depth_stencil: [None, None, None, None],
                cull: MTLCullMode::None,
                front_ccw: false,
                fill: MTLTriangleFillMode::Fill,
                depth_bias: (0.0, 0.0, 0.0),
                depth_clip: true,
                rootsig: None,
                needs_draw_params: true,
                vb_slots: 3,
                skip: false,
                rt_formats: [0; 8],
                sample_count: 1,
                emu: None,
                so: None,
                depth_variants: None,
                strip_cut: 0,
                geo_reads: false,
                writes_uavs: false,
                geo_writes_uavs: false,
                geo_uav_access: false,
                uav_access: false,
                shader_hashes: [0; 2],
                rr_geo: Default::default(),
                rtc_ps: Default::default(),
            };
            let buf = Arc::new(crate::device::Buffer::create(&dev, 4096, wire::M4DX_HEAP_UPLOAD).unwrap());
            let va = buf.gpu_va;
            let (hp, hb) = (handles::into_handle(handles::Object::Pipeline(Arc::new(p))), handles::into_handle(handles::Object::Buffer(buf)));
            let ctx = EncodeContext::create(&dev).unwrap();
            INDEX_BUFFERS.with(|v| v.borrow_mut().clear());
            Rig { dev, ctx, n: 0, pipeline: hp, buffer: hb, va }
        }

        /// Encodes a list that binds the pipeline, then `cmds`.
        fn list(&mut self, cmds: &[Vec<u8>]) {
            let start = [cmd!(m4dx_cmd_set_handle, wire::M4DX_OP_SET_PIPELINE, handle: self.pipeline), cmd!(m4dx_cmd_set_u32, wire::M4DX_OP_SET_TOPOLOGY, value: 4)];
            self.ctx.encode(&[start.concat(), cmds.concat()].concat(), (self.n, self.n + 1)).unwrap();
            self.n += 1;
        }

        fn slot(&self, i: usize) -> u64 {
            self.ctx.enc.tab[i].load(Relaxed)
        }

        fn vb(slot: u32, gpu_va: u64, size: u32) -> Vec<u8> {
            Rig::vb_stride(slot, gpu_va, size, 16)
        }

        fn vb_stride(slot: u32, gpu_va: u64, size: u32, stride: u32) -> Vec<u8> {
            let mut views: [wire::m4dx_vertex_buffer_view; 32] = unsafe { std::mem::zeroed() };
            views[0] = wire::m4dx_vertex_buffer_view { gpu_va, size, stride };
            cmd!(m4dx_cmd_set_vertex_buffers, wire::M4DX_OP_SET_VERTEX_BUFFERS, start: slot, count: 1, vb: views)
        }

        fn ib(gpu_va: u64, size: u32) -> Vec<u8> {
            cmd!(m4dx_cmd_set_index_buffer, wire::M4DX_OP_SET_INDEX_BUFFER, gpu_va: gpu_va, size: size, format: 57)
        }

        fn draw() -> Vec<u8> {
            cmd!(m4dx_cmd_draw, wire::M4DX_OP_DRAW, vertex_count: 3, instance_count: 1)
        }

        fn indirect(&self, kind: u32, n: u32) -> Vec<u8> {
            cmd!(m4dx_cmd_execute_indirect, wire::M4DX_OP_EXECUTE_INDIRECT, args: self.buffer, args_offset: 1024, kind: kind, stride: 20, max_count: n)
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            for h in [self.pipeline, self.buffer] {
                unsafe { handles::release_now(h) };
            }
        }
    }

    #[test]
    fn indirect_draws_bind_their_record_as_draw_arguments() {
        let mut r = Rig::new();
        let u16_at = |va: u64, r: &Rig| unsafe {
            let c = r.ctx.up.chunks.iter().find(|c| (c.0.gpu_va..c.0.gpu_va + UPLOAD_CHUNK).contains(&va)).expect("not upload memory");
            std::ptr::read((c.0.cpu_ptr + va - c.0.gpu_va) as *const u16)
        };
        let l = [Rig::vb(0, r.va, 256), Rig::vb(1, r.va, 256), r.indirect(wire::M4DX_INDIRECT_DRAW, 2)];
        r.list(&l);
        assert_eq!(r.slot(4), r.va + 1024 + 20, "the second record");
        assert_eq!(u16_at(r.slot(5), &r), 0, "not indexed");
        // After a direct draw, whose arguments the slots then hold; 16-bit indices.
        let l = [Rig::draw(), Rig::ib(r.va, 64), r.indirect(wire::M4DX_INDIRECT_DRAW_INDEXED, 1)];
        r.list(&l);
        assert_eq!(r.slot(4), r.va + 1024);
        assert_eq!(u16_at(r.slot(5), &r), 1, "16-bit indices");
    }

    #[test]
    fn a_null_vertex_buffer_reads_zeros() {
        let mut r = Rig::new();
        let l = [Rig::vb(0, r.va, 256), Rig::vb(1, r.va + 256, 256), Rig::vb(2, r.va + 512, 256), Rig::draw()];
        r.list(&l);
        assert_eq!((r.slot(VERTEX_BUFFER_BASE), r.slot(VERTEX_BUFFER_BASE + 1)), (r.va, r.va + 256));
        assert_eq!(r.slot(VERTEX_BUFFER_BASE + 2), UNKNOWN, "the pipeline doesn't fetch from slot 2");
        let zeros = r.dev.null_vertices().unwrap();
        // The next list binds slot 0 only.
        let l = [Rig::vb(0, r.va, 256), Rig::draw()];
        r.list(&l);
        assert_eq!((r.slot(VERTEX_BUFFER_BASE), r.slot(VERTEX_BUFFER_BASE + 1)), (r.va, zeros));
        // Size 0: a null view too, whatever its address.
        let l = [Rig::vb(0, r.va, 0), Rig::vb(1, r.va, 256), Rig::draw()];
        r.list(&l);
        assert_eq!((r.slot(VERTEX_BUFFER_BASE), r.slot(VERTEX_BUFFER_BASE + 1)), (zeros, r.va));
    }

    /// M4DX_TABLE_DIET with null views: Metal's table gets a write exactly when a slot's address or stride changes.
    #[test]
    fn the_table_diet_skips_only_unchanged_vertex_buffers() {
        let mut r = Rig::new();
        let (va, zeros) = (r.va, r.dev.null_vertices().unwrap());
        const B: usize = VERTEX_BUFFER_BASE;
        // Encodes `cmds` and a draw as one list: the writes to the two vertex-buffer slots.
        let mut writes = |cmds: &[Vec<u8>]| {
            TABLE_WRITES.with(|w| w.borrow_mut().clear());
            r.list(&[cmds.concat(), Rig::draw()]);
            TABLE_WRITES.with(|w| w.borrow().iter().copied().filter(|w| (B..B + 2).contains(&w.0)).collect::<Vec<_>>())
        };
        let (a, b) = (Rig::vb(0, va, 256), Rig::vb(1, va + 256, 256));
        assert_eq!(writes(&[a.clone(), b.clone()]), [(B, va, 16), (B + 1, va + 256, 16)], "the first draw");
        assert_eq!(writes(&[a.clone(), b.clone()]), [], "the same buffers");
        // Slot 1 unbound (a list starts without views), then unbound by a null view with some address: zeros, once.
        assert_eq!(writes(&[a.clone()]), [(B + 1, zeros, 0)], "a buffer becomes null");
        assert_eq!(writes(&[a.clone(), Rig::vb(1, va + 256, 0)]), [], "null stays null, whatever its address");
        assert_eq!(writes(&[a.clone(), b.clone()]), [(B + 1, va + 256, 16)], "null becomes the buffer from before");
        assert_eq!(writes(&[a.clone(), Rig::vb_stride(1, va + 256, 256, 32)]), [(B + 1, va + 256, 32)], "another stride only");
        // Inside one list and one pass: buffer, null, buffer.
        let l = [a.clone(), b.clone(), Rig::draw(), Rig::vb(0, va, 0), Rig::draw(), Rig::draw(), a];
        assert_eq!(writes(&l), [(B + 1, va + 256, 16), (B, zeros, 0), (B, va, 16)], "within a list");
    }

    #[test]
    fn an_indexed_indirect_draw_without_index_buffer_reads_index_0() {
        let mut r = Rig::new();
        let n = wire::M4DX_INDIRECT_DRAW_INDEXED;
        let va = r.va;
        let l = [r.indirect(n, 1), Rig::ib(va, 0), r.indirect(n, 1), Rig::ib(va, 64), r.indirect(n, 1)];
        r.list(&l);
        let zeros = r.dev.null_vertices().unwrap();
        assert_eq!(INDEX_BUFFERS.with(|v| v.borrow().clone()), [(zeros, 4), (zeros, 4), (va, 64)]);
    }

    /// No GPU work: the queued call has no lists.
    #[test]
    fn a_dropped_queue_ends_its_submit_thread() {
        let q = Arc::new(Queue::create(&Arc::new(Device::create().expect("device"))).expect("queue"));
        q.enqueue(DeferredOp::Submit(Vec::new()));
        q.drain();
        let d = Arc::downgrade(&q.deferred);
        drop(q);
        let t = std::time::Instant::now();
        while d.strong_count() != 0 {
            assert!(t.elapsed().as_secs() < 5, "the submit thread is still there");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn chunk_cut_rules() {
        use wire::*;
        // A list whose last command other than state, discards and barriers is a draw may leave its pass open.
        assert!(may_leave_pass(&list(&[M4DX_OP_DISPATCH, M4DX_OP_DRAW, M4DX_OP_BARRIER, M4DX_OP_SET_PIPELINE, M4DX_OP_DISCARD]), CutRules::default()));
        assert!(!may_leave_pass(&list(&[M4DX_OP_DRAW, M4DX_OP_DISPATCH, M4DX_OP_BARRIER]), CutRules::default()));
        assert!(!may_leave_pass(&list(&[M4DX_OP_DRAW_INDEXED, M4DX_OP_WRITE_QUERY]), CutRules::default()));
        assert!(!may_leave_pass(&list(&[M4DX_OP_SET_PIPELINE]), CutRules::default()));
        // A list may continue a pass if a draw comes before anything but state and barriers.
        assert!(may_adopt_carry(&list(&[M4DX_OP_BARRIER, M4DX_OP_SET_PIPELINE, M4DX_OP_DRAW_INDEXED]), CutRules::default()));
        assert!(!may_adopt_carry(&list(&[M4DX_OP_BARRIER, M4DX_OP_CLEAR_RTV, M4DX_OP_DRAW]), CutRules::default()));
        // M4DX_TS_MERGE=pass: a timestamp neither ends a pass nor keeps the next list from continuing it.
        let ts = |kind: u32| {
            let size = size_of::<m4dx_cmd_write_query>();
            let mut c: m4dx_cmd_write_query = unsafe { std::mem::zeroed() };
            c.h.op = M4DX_OP_WRITE_QUERY as _;
            c.h.size = size as _;
            c.kind = kind;
            unsafe { std::slice::from_raw_parts(&c as *const _ as *const u8, size) }.to_vec()
        };
        for (kind, held, want) in [(M4DX_QUERY_TIMESTAMP, true, true), (M4DX_QUERY_TIMESTAMP, false, false), (M4DX_QUERY_OCCLUSION_END, true, false)] {
            assert_eq!(may_leave_pass(&[rec(M4DX_OP_DRAW), ts(kind)].concat(), CutRules { ts_held: held, ..Default::default() }), want);
            assert_eq!(may_adopt_carry(&[ts(kind), rec(M4DX_OP_SET_PIPELINE), rec(M4DX_OP_DRAW)].concat(), CutRules { ts_held: held, ..Default::default() }), want);
        }
        // M4DX_EI_CARRY: an ExecuteIndirect of draws continues a pass, unless it needs a kernel first (count buffer, root arguments).
        let ei = |kind: u32, count_buffer: u64, npatch: u32| {
            let size = size_of::<m4dx_cmd_execute_indirect>();
            let mut c: m4dx_cmd_execute_indirect = unsafe { std::mem::zeroed() };
            c.h.op = M4DX_OP_EXECUTE_INDIRECT as _;
            c.h.size = size as _;
            (c.kind, c.count_buffer, c.npatch) = (kind, count_buffer, npatch);
            unsafe { std::slice::from_raw_parts(&c as *const _ as *const u8, size) }.to_vec()
        };
        let on = CutRules { ei_carry: true, ..Default::default() };
        for (kind, count, npatch, adopt, leave) in [
            (M4DX_INDIRECT_DRAW_INDEXED, 0, 0, true, true),
            (M4DX_INDIRECT_DRAW, 1, 0, false, true),
            (M4DX_INDIRECT_DRAW, 0, 1, false, true),
            (M4DX_INDIRECT_DISPATCH, 0, 0, false, false),
        ] {
            let r = ei(kind, count, npatch);
            assert_eq!((may_adopt_carry(&r, on), may_leave_pass(&r, on)), (adopt, leave));
            assert_eq!((may_adopt_carry(&r, CutRules::default()), may_leave_pass(&r, CutRules::default())), (false, false));
            // With held timestamps a list that ends with one leaves its pass open.
            assert_eq!(may_leave_pass(&r, CutRules { ts_held: true, ..Default::default() }), leave);
        }
        // M4DX_TS_MERGE=auto: a timestamp between the last draw of a list and the first of the next one, not one before or after them.
        let (t, d) = (ts(M4DX_QUERY_TIMESTAMP), ei(M4DX_INDIRECT_DRAW, 0, 0));
        let (b, x) = (rec(M4DX_OP_BARRIER), rec(M4DX_OP_DISPATCH));
        let cat = |v: &[&[u8]]| v.concat();
        for (prev, next, want) in [
            (cat(&[&d, &t, &b]), cat(&[&b, &d]), true),
            (cat(&[&d]), cat(&[&b, &t, &d]), true),
            (cat(&[&t, &d, &b]), cat(&[&d, &t]), false),
            (cat(&[&d, &t, &x]), cat(&[&d]), false),
            (cat(&[&d]), cat(&[&x, &t, &d]), false),
        ] {
            assert_eq!(stamp_between(&prev, &next), want);
        }
    }

    #[test]
    fn pass_keep_rules() {
        // Copy / render-target / depth writes of earlier encoders, read -> read: kept in the pass.
        for (b, a) in [(0x400, 0x1), (0x400, 0x2), (0x4, 0xc0), (0x10, 0x80), (0x80, 0x400), (0xc0, 0x4), (0x800, 0x200), (0x1, 0x40)] {
            assert!(keep_states(b, a, true), "{b:#x} -> {a:#x}");
        }
        // Out of UNORDERED_ACCESS only when no draw of the pass may have written UAVs.
        assert!(keep_states(0x8, 0x1, false) && keep_states(0x8, 0xc0, false));
        assert!(!keep_states(0x8, 0x1, true));
        // Into UNORDERED_ACCESS: kept (inpass_war ends the pass at a later UAV-writing draw).
        assert!(keep_states(0xc0, 0x8, false) && keep_states(0x1, 0x8, true));
        // COMMON, STREAM_OUT: the pass ends as before.
        for (b, a) in [(0x0, 0x1), (0x400, 0x0), (0x100, 0x1), (0x1, 0x100), (0x8, 0x0)] {
            assert!(!keep_states(b, a, false), "{b:#x} -> {a:#x}");
        }
    }

    #[test]
    fn attachment_transition_rules() {
        let view = |texture, mip, slice, slices| wire::m4dx_rt_view { texture, format: 0, mip, slice, slices };
        let mut r: wire::m4dx_cmd_set_render_targets = unsafe { std::mem::zeroed() };
        (r.has_depth, r.depth) = (1, view(0x10, 0, 0, 1));
        let t = |texture, before, after| {
            let mut c: wire::m4dx_cmd_barrier = unsafe { std::mem::zeroed() };
            (c.texture, c.state_before, c.state_after) = (texture, before, after);
            c
        };
        // Sampled after it was written, or written after it was sampled, COMMON and copies: the pass ends.
        for (b, a) in [(0x10, 0xa0), (0x10, 0x80), (0xa0, 0x10), (0x20, 0xa0), (0x10, 0), (0, 0x10), (0x10, 0x800)] {
            assert!(leaves_attachment(&r, &t(0x10, b, a), u32::MAX), "{b:#x} -> {a:#x}");
        }
        // Only tested, or another texture: it stays open.
        assert!(!leaves_attachment(&r, &t(0x10, 0x10, 0x20), u32::MAX) && !leaves_attachment(&r, &t(0x10, 0x20, 0x10), u32::MAX));
        assert!(!leaves_attachment(&r, &t(0x20, 0x10, 0xa0), u32::MAX));
        // Mip 1, slices 2 and 3 of a texture with 4 mips and 6 layers; the second plane; 3D textures have no slices here.
        let v = view(0x10, 1, 2, 2);
        for (sub, hit) in [(u32::MAX, true), (9, true), (13, true), (5, false), (8, false), (17, false), (24 + 9, true)] {
            assert_eq!(view_has(&v, sub, Some((4, 6))), hit, "{sub}");
        }
        assert!(view_has(&v, 1, Some((4, 0))) && !view_has(&v, 0, Some((4, 0))) && view_has(&v, 0, None));
    }

    /// Depth written, then DEPTH_READ | PIXEL_SHADER_RESOURCE with the view still bound, then a draw that samples it: two
    /// passes. DEPTH_READ alone needs only one. (Encoded only, nothing is committed.)
    #[test]
    fn depth_sampled_after_its_transition_gets_a_new_pass() {
        let mut r = Rig::new();
        let t = crate::device::Texture::create(&r.dev, 64, 64, 40, wire::M4DX_TEXTURE_DEPTH_STENCIL, 1, 1).expect("texture");
        let h = handles::into_handle(handles::Object::Texture(Arc::new(t)));
        // A pipeline for the depth attachment that needs nothing else.
        let src = "#include <metal_stdlib>\nusing namespace metal;\nvertex float4 vs(uint i [[vertex_id]]) { return float4(i, 0, 0, 1); }\n";
        let lib = r.dev.mtl.newLibraryWithSource_options_error(&objc2_foundation::NSString::from_str(src), None).unwrap();
        let d = MTLRenderPipelineDescriptor::new();
        d.setVertexFunction(lib.newFunctionWithName(&objc2_foundation::NSString::from_str("vs")).as_deref());
        d.setDepthAttachmentPixelFormat(MTLPixelFormat::Depth32Float);
        let state = r.dev.mtl.newRenderPipelineStateWithDescriptor_error(&d).unwrap();
        let old = std::mem::replace(&mut r.pipeline, handles::into_handle(handles::Object::Pipeline(Arc::new(Pipeline {
            device: r.dev.clone(),
            state: crate::pso_defer::Lazy::ready(state),
            depth_stencil: [None, None, None, None],
            cull: MTLCullMode::None,
            front_ccw: false,
            fill: MTLTriangleFillMode::Fill,
            depth_bias: (0.0, 0.0, 0.0),
            depth_clip: true,
            rootsig: None,
            needs_draw_params: false,
            vb_slots: 0,
            skip: false,
            rt_formats: [0; 8],
            sample_count: 1,
            emu: None,
            so: None,
            depth_variants: None,
            strip_cut: 0,
            geo_reads: false,
            writes_uavs: false,
            geo_writes_uavs: false,
            geo_uav_access: false,
            uav_access: false,
            shader_hashes: [0; 2],
            rr_geo: Default::default(),
            rtc_ps: Default::default(),
        }))));
        unsafe { handles::release_now(old) };
        sync_fuzz::trace::install(&r.dev);
        let view = wire::m4dx_rt_view { texture: h, format: 40, mip: 0, slice: 0, slices: 1 };
        for (after, passes) in [(0xa0, 2), (0x80, 2), (0x20, 1)] {
            let l = [
                cmd!(m4dx_cmd_set_render_targets, wire::M4DX_OP_SET_RENDER_TARGETS, has_depth: 1, depth: view),
                Rig::draw(),
                cmd!(m4dx_cmd_barrier, wire::M4DX_OP_BARRIER, texture: h, state_before: 0x10, state_after: after),
                Rig::draw(),
            ];
            sync_fuzz::trace::start();
            r.list(&l);
            let n = sync_fuzz::trace::stop().iter().filter(|e| matches!(e, sync_fuzz::trace::Ev::Open(true, ..))).count();
            assert_eq!(n, passes, "DEPTH_WRITE -> {after:#x}");
        }
        unsafe { handles::release_now(h) };
    }

    /// A list start with nothing to wait for (the first list of a call).
    fn first_list() -> Sync {
        let mut s = Sync::default();
        s.adopt_tail(SyncTail::default());
        s
    }

    fn next_list(mut s: Sync) -> Sync {
        let mut n = Sync::default();
        n.adopt_tail(s.take_tail());
        n
    }

    /// M4DX_SYNC_CHAIN with barriers of single subresources: one's transition doesn't forget another's wait.
    #[test]
    fn chain_subresources() {
        if !narrow_stages() || !uav_track() {
            return;
        }
        let _on = Switches::on();
        let mut s = first_list();
        s.uav_access = MTLStages::Dispatch;
        s.partial = true;
        // Mip 0: written by a dispatch, to PIXEL_SHADER_RESOURCE; mip 1 the other way; mip 0 on to NON_PIXEL.
        s.barrier(0x10, 0x8, 0x80);
        s.barrier(0x10, 0x80, 0x8);
        s.geo_wait = MTLStages::empty();
        s.geo_res.clear();
        s.barrier(0x10, 0x80, 0x40);
        let geo = s.geo_res.iter().fold(s.geo_wait, |a, e| a | e.1);
        assert!(geo.contains(MTLStages::Dispatch | MTLStages::Fragment), "{geo:?}");
    }

    /// M4DX_COPY_TAIL: what M4DX's own wait (pending_all) covers goes on to the next list when no encoder took it.
    #[test]
    fn copy_tail_barriers() {
        let _on = Switches::on();
        let has = |t: Option<(MTLStages, MTLStages)>, a, b| t.is_some_and(|t| t.0.contains(a) && t.1.contains(b));
        // Copy from T, T back to RENDER_TARGET, one or more copies.
        for copies in 1..4 {
            let mut s = first_list();
            s.pending_all();
            s.barrier(0x10, 0x800, 0x4);
            (0..copies).for_each(|_| s.pending_all());
            // Inside the list nothing differs: the own wait on everything, no D3D12 part.
            assert!(s.pending == Sync::slots(MTLStages::All, MTLStages::All) && s.app == [None, None] && s.recorded.is_none());
            assert!(has(s.tail(), MTLStages::Blit, MTLStages::Fragment), "{copies} copies");
            assert!(has(next_list(s).pending[1], MTLStages::Blit, MTLStages::Fragment), "{copies} copies");
        }
        // Barriers before and after the copy.
        let mut s = first_list();
        s.barrier(0x10, 0x4, 0x80);
        s.pending_all();
        s.barrier(0x20, 0x400, 0x4);
        let (t, n) = (s.tail(), next_list(s));
        assert!(has(t, MTLStages::Fragment | MTLStages::Blit, MTLStages::Fragment) && has(n.pending[1], MTLStages::Fragment | MTLStages::Blit, MTLStages::Fragment));
        // A barrier an encoder had taken before the copy isn't asked for again.
        let mut s = first_list();
        s.barrier(0x10, 0x4, 0x80);
        s.taken(1, MTLStages::Fragment);
        s.pending_all();
        assert!(s.tail().is_none() && next_list(s).pending == [None, None]);
    }

    #[test]
    fn copy_tail_attachments() {
        let _on = Switches::on();
        let mut s = first_list();
        s.attachments = vec![1, 2];
        s.pending_all();
        assert!(s.attachments.is_empty());
        s.pending_all();
        assert_eq!(next_list(s).attachments, [1, 2]);
    }

    #[test]
    fn copy_tail_geometry_waits() {
        let _on = Switches::on();
        if !narrow_stages() {
            return;
        }
        for rr in [false, true] {
            let mut s = first_list();
            s.rr = rr;
            s.barrier(0x10, 0x4, 0x40);
            assert!(s.geo_pending());
            s.pending_all();
            assert!(!s.geo_pending());
            // One recorded after the copy.
            s.barrier(0x20, 0x400, 0x40);
            let n = next_list(s);
            let all = n.geo_res.iter().fold(n.geo_wait, |a, e| a | e.1);
            assert!(all.contains(MTLStages::Fragment | MTLStages::Blit), "rr {rr}: {all:?}");
            assert_eq!(n.geo_res.len(), if rr { 2 } else { 0 });
        }
    }

    #[test]
    fn copy_tail_uav_accesses() {
        let _on = Switches::on();
        if !uav_track() || !narrow_stages() {
            return;
        }
        let waits = |s: &Sync, after| s.pending[0].is_some_and(|p| p.0.contains(after) && p.1.contains(MTLStages::Dispatch));
        // UAV accesses, a copy; the UAV barrier comes in the next list,
        let mut s = first_list();
        s.uav_access = MTLStages::Dispatch;
        s.pending_all();
        assert!(s.uav_access.is_empty());
        let mut n = next_list(s);
        n.barrier(0, 0x8, 0x8);
        assert!(waits(&n, MTLStages::Dispatch));
        // or after the copy: it finds no access in the list's own state.
        let mut s = first_list();
        s.uav_access = MTLStages::Dispatch;
        s.pending_all();
        s.barrier(0, 0x8, 0x8);
        assert!(s.app == [None, None]);
        let n = next_list(s);
        assert!(waits(&n, MTLStages::Dispatch) && n.uav_access.is_empty() && n.geo_pending() && n.uav_geo_deferred);
        // A UAV clear is M4DX's own work, maybe a copy: the next list's barrier or transition waits for it.
        for after in [0x8, 0x40] {
            let mut s = first_list();
            s.pending_all();
            s.held_uav_write();
            let mut n = next_list(s);
            n.barrier(if after == 8 { 0 } else { 0x10 }, 0x8, after);
            assert!(waits(&n, Sync::COMPUTE), "{after:x}");
        }
    }

    #[test]
    fn relax_copy_conflicts() {
        // M4DX_BARRIER_RELAX=c: Hellblade's mip/slice uploads from one upload buffer into one texture don't
        // conflict; the same subresource, overlapping buffer ranges and read-after-write do.
        let up = 0x10;
        let a = CopyAccess { src: CopyAccess::range(up, 0, 4096), dst: CopyAccess::sub(0x20, 0, 3, 0) };
        let b = CopyAccess { src: CopyAccess::range(up, 4096, 1024), dst: CopyAccess::sub(0x20, 1, 3, 0) };
        let c = CopyAccess { src: CopyAccess::range(up, 8192, 64), dst: CopyAccess::sub(0x20, 0, 4, 0) };
        assert!(!b.conflicts(&a) && !c.conflicts(&a) && !c.conflicts(&b));
        let same = CopyAccess { src: CopyAccess::range(up, 9000, 64), dst: CopyAccess::sub(0x20, 0, 3, 0) };
        assert!(same.conflicts(&a));
        // Stencil plane vs depth plane of one subresource: different keys.
        let st = CopyAccess { src: CopyAccess::range(up, 0, 64), dst: CopyAccess::sub(0x20, 0, 3, 1) };
        assert!(!st.conflicts(&a));
        // Buffer -> buffer: overlapping destination ranges, or reading what an earlier copy wrote.
        let w = CopyAccess { src: CopyAccess::range(up, 0, 256), dst: CopyAccess::range(0x30, 256, 256) };
        let w2 = CopyAccess { src: CopyAccess::range(up, 0, 256), dst: CopyAccess::range(0x30, 511, 8) };
        let w3 = CopyAccess { src: CopyAccess::range(up, 0, 256), dst: CopyAccess::range(0x30, 512, 8) };
        let r = CopyAccess { src: CopyAccess::range(0x30, 300, 4), dst: CopyAccess::range(0x40, 0, 4) };
        let war = CopyAccess { src: CopyAccess::range(up, 0, 4), dst: CopyAccess::range(0x30, 300, 4) };
        assert!(w2.conflicts(&w) && !w3.conflicts(&w) && r.conflicts(&w) && war.conflicts(&r));
        // Whole resources (handles only) conflict with any range of the same resource.
        let whole = CopyAccess::handles(up, 0x30);
        assert!(whole.conflicts(&w3) && !whole.conflicts(&a));
        assert!(!CopyAccess::default().known() && CopyAccess::range(1, u64::MAX - 1, 8) == (1, 0, u64::MAX));
    }

    #[test]
    fn read_noop_rules() {
        let geometry = MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh;
        // UNORDERED_ACCESS -> NON_PIXEL|PIXEL_SHADER_RESOURCE defers its geometry wait (to SRV/UAV-reading
        // draws), and a following transition to a state read by vertex fetch, constant reads, index fetch
        // or indirect arguments must keep its barrier (HZD's 0x8 -> 0xc0 -> 0x1).
        assert_eq!(state_stages(0xc0) & geometry & !strict_stages(0xc0), geometry);
        for (b, a) in [(0xc0, 0x1), (0x40, 0x2), (0xc0, 0x2), (0x8c0, 0x200), (0x40, 0x41), (0xc0, 0x3)] {
            assert!(!Sync::read_noop_skips(b, a, true), "{b:#x} -> {a:#x}");
        }
        // Without narrow stages nothing is deferred: only the stage sets count.
        assert!(Sync::read_noop_skips(0xc0, 0x1, false));
        // Hellblade's VERTEX_AND_CONSTANT_BUFFER -> + NON_PIXEL/PIXEL_SHADER_RESOURCE and its way back.
        for (b, a) in [(0x1, 0xc1), (0x1, 0x41), (0xc1, 0x1), (0xc0, 0x40), (0xc0, 0x80), (0x40, 0x40)] {
            assert!(Sync::read_noop_skips(b, a, true), "{b:#x} -> {a:#x}");
        }
        // Not read-only, or adds stages.
        for (b, a) in [(0x8, 0x1), (0x1, 0x8), (0x80, 0x40), (0x2, 0x1), (0x800, 0x1), (0x0, 0x1)] {
            assert!(!Sync::read_noop_skips(b, a, true) && !Sync::read_noop_skips(b, a, false), "{b:#x} -> {a:#x}");
        }
        // M4DX_UAV_TRACK: leaving UNORDERED_ACCESS for a state with immediate geometry waits while a UAV
        // barrier's geometry wait is still deferred waits for every shader stage; SRV states may use uav_access.
        for a in [0x1, 0x41, 0xc1, 0x9] {
            assert!(!Sync::uav_track_masks(a, true), "{a:#x}");
            assert!(Sync::uav_track_masks(a, false), "{a:#x}");
        }
        for a in [0x40, 0x80, 0xc0, 0x8, 0x48] {
            assert!(Sync::uav_track_masks(a, true), "{a:#x}");
        }
        assert!(!Sync::uav_track_masks(0x2, false) && !Sync::uav_track_masks(0x200, true));
    }
}
