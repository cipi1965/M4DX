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
use crate::pipeline::{ComputePipeline, MAX_VERTEX_BUFFERS, Pipeline, RootSig, VERTEX_BUFFER_BASE};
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
}

pub enum DeferredOp {
    /// The streams of one ExecuteCommandLists call (copied: the app may reset its lists right away), and with
    /// M4DX_ENCODE_EARLY each list's encode from Close (empty otherwise).
    Submit(Vec<Vec<u8>>, Vec<Option<Arc<Encoded>>>),
    /// With M4DX_GPU_EVENT, the fence's GPU event the call promised the signal on (Fence::gpu_promise).
    Signal(Arc<crate::device::Fence>, u64, Option<Mtl<ProtocolObject<dyn MTLEvent>>>),
    /// M4DX_WAIT_GATE=1: ID3D12CommandQueue::Wait on the fence's event at the call, held on the queue's thread
    /// until the value is signalled or promised (`gate_wait`), then encoded.
    Wait(Arc<crate::device::Fence>, Mtl<ProtocolObject<dyn MTLSharedEvent>>, u64),
    /// M4DX_PRESENT_ASYNC=1: IDXGISwapChain::Present of this back buffer with this sync interval.
    Present(Arc<crate::swapchain::Swapchain>, Arc<crate::device::Texture>, u32),
}

// SAFETY: fences and streams are only used by the queue's thread once queued.
unsafe impl Send for DeferredOp {}

pub struct QueueState {
    /// GPU timeline of this queue: value N is signalled after the Nth commit completes.
    timeline: Mtl<ProtocolObject<dyn MTLSharedEvent>>,
    /// The timeline as the CPU sees it (`timeline` itself, or with M4DX_GPU_EVENT the commit feedback handlers).
    tl: Arc<crate::gpuevent::Timeline>,
    /// M4DX_GPU_EVENT: a queue Wait was encoded after the last commit.
    waited: bool,
    /// M4DX_GPU_EVENT: the last value `timeline` was signalled with (only for Signals that signal a fence's shared event).
    tl_signalled: u64,
    next_value: u64,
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
    /// chunk from it (`ChunkIn`), and the chunk is committed only if the actual state matches.
    chunk_hist: std::collections::HashMap<(usize, usize), ChunkIn>,
    /// M4DX_WAIT_CHECK=1: an event this queue signals right after each Wait, and its last value (`wait_check`).
    wait_probe: Option<(Mtl<ProtocolObject<dyn MTLSharedEvent>>, u64)>,
}

const UPLOAD_CHUNK: u64 = 1 << 20;

/// Frame replay (tools/replay): called on completion of every commit with (COMMIT_TAG at commit time, GPU start,
/// GPU end in seconds, command buffers in the commit). Unset in the layer: one check per commit.
pub type CommitTimingHook = Box<dyn Fn(u64, f64, f64, usize) + Send + std::marker::Sync>;
pub static COMMIT_TIMING: std::sync::OnceLock<CommitTimingHook> = std::sync::OnceLock::new();
pub static COMMIT_TAG: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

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
        let timeline = device.mtl.newSharedEvent()?;
        let tl = crate::gpuevent::Timeline::new(&timeline);
        let submitted = device.register_timeline(&tl);
        Some(Queue {
            device: device.clone(),
            mtl: Mtl(mtl),
            enc: Encoder::create(device)?,
            deferred: Arc::new(Deferred::default()),
            idle: Default::default(),
            state: Mutex::new(QueueState { timeline: Mtl(timeline), tl, waited: false, tl_signalled: 0, next_value: 0, submitted, allocators: Vec::new(), upload: UploadRing::default(), ctxs: Vec::new(), inflight: Vec::new(), chunk_hist: std::collections::HashMap::new(), wait_probe: None }),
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
            waited = true;
            st = d.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        if waited {
            crate::stats::add_time(crate::stats::QUEUE_DRAIN, t.elapsed().as_nanos() as u64);
        }
    }

    /// M4DX_ENCODE_ASYNC=queue: queues an op for this queue's thread (started on first use).
    pub fn enqueue(self: &Arc<Self>, op: DeferredOp) {
        let ticket = crate::encode_pool::ticket();
        let d = &self.deferred;
        let mut st = d.st.lock().unwrap_or_else(|e| e.into_inner());
        st.ops.push_back((op, ticket));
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
            DeferredOp::Submit(streams, encs) if encs.iter().any(Option::is_some) => {
                crate::idle::mark(crate::idle::QT_ENCODE);
                let refs: Vec<&[u8]> = streams.iter().map(|s| s.as_slice()).collect();
                if let Err(e) = self.submit_early(&refs, encs) {
                    eprintln!("m4dx: submit: {e}");
                }
            }
            DeferredOp::Submit(streams, _) => {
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
            }
            DeferredOp::Wait(f, ev, v) => {
                crate::idle::mark(crate::idle::QT_SIGNAL);
                gate_wait(&f, &ev, v);
                let mut st = self.lock_now();
                self.wait_gpu(&mut st, &f, &ev, v);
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
        if crate::gpuevent::on() {
            st.waited = true;
            // A GPU signal of the value was issued on the fence's GPU event: wait there (free on Apple8).
            if let Some(ev) = f.gpu_wait_event(event, value) {
                crate::stats::count(crate::stats::GPU_EVENT_WAITS, 1);
                crate::passlog::line(|| format!("Wg {value}"));
                self.mtl.waitForEvent_value(&ev, value);
                return;
            }
            crate::passlog::line(|| format!("Ws {value} {}", event.signaledValue()));
            f.note_shared_wait(event, value);
        }
        crate::stats::count(crate::stats::SHARED_WAITS, 1);
        self.mtl.waitForEvent_value(ProtocolObject::from_ref(event), value);
        if wait_check() {
            self.wait_check(st, f, event, value);
        }
    }

    /// M4DX_WAIT_CHECK=1: signals this queue's probe event right after a Wait and, when the GPU gets there,
    /// checks that the waited event has the value. Metal 4 lets a queue go past a waitForEvent that hasn't
    /// resolved after ~4 s, and (seen with HZD under M4DX running) past every queue wait in the system for a while,
    /// with no error (research/gpu_wait_contention.md). Outstanding waits are tracked for `wait_watchdog`.
    fn wait_check(&self, st: &mut QueueState, f: &crate::device::Fence, event: &ProtocolObject<dyn MTLSharedEvent>, value: u64) {
        if st.wait_probe.is_none() {
            let Some(e) = self.device.mtl.newSharedEvent() else { return };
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

    /// ID3D12CommandQueue::Signal with the queue state locked.
    pub fn signal_locked(&self, st: &mut QueueState, f: &crate::device::Fence, value: u64) {
        let ev = f.event();
        if value < ev.signaledValue() {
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
            // Otherwise the forward's commit must come after a Wait encoded since the last one.
            if !shared && st.waited {
                crate::passlog::line(|| "Ge".to_string());
                if let Some(cb) = self.begin(st) {
                    self.end_and_commit(st, &cb);
                    crate::stats::count(crate::stats::GPU_EVENT_EMPTY_COMMITS, 1);
                }
            }
            for ev in &evs {
                self.mtl.signalEvent_value(ev, value);
            }
            crate::stats::count(crate::stats::GPU_EVENT_SIGNALS, evs.len() as u64);
            if !shared {
                st.tl.forward(st.next_value, f.forward_target(value), value);
                return;
            }
            // The timeline first, so a CPU observer of the value finds the timestamp jobs of these commits due.
            if st.tl_signalled < st.next_value {
                st.tl_signalled = st.next_value;
                self.mtl.signalEvent_value(ProtocolObject::from_ref(&*st.timeline.0), st.next_value);
                crate::stats::count(crate::stats::SHARED_SIGNALS, 1);
            }
            crate::passlog::line(|| format!("Gs {value}"));
        }
        let ev = f.event();
        self.mtl.signalEvent_value(ProtocolObject::from_ref(&*ev), value);
        crate::stats::count(crate::stats::SHARED_SIGNALS, 1);
        f.note_gpu_signal(&ev, value);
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
        !(ecl_idle_skip() && st.tl.value() >= st.next_value)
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
        self.commit_ended_span(st, &[cb], Some(slot));
    }

    /// Commits ended command buffers, in order, with one commit call; then advances the timeline.
    fn commit_ended(&self, st: &mut QueueState, cbs: &[&ProtocolObject<dyn MTL4CommandBuffer>]) {
        self.commit_ended_span(st, cbs, None)
    }

    fn commit_ended_span(&self, st: &mut QueueState, cbs: &[&ProtocolObject<dyn MTL4CommandBuffer>], span: Option<usize>) {
        if cbs.is_empty() {
            return;
        }
        // Encoding may have created resources (upload-ring chunks); they must be resident too.
        self.device.commit_residency();
        let mut ptrs: Vec<NonNull<ProtocolObject<dyn MTL4CommandBuffer>>> = cbs.iter().map(|c| NonNull::from(*c)).collect();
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
        let handler = block2::RcBlock::new(move |fb: NonNull<ProtocolObject<dyn MTL4CommitFeedback>>| {
            static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if let Some(b) = &ts_batches {
                crate::timestamps::completed(b);
            }
            // After the timestamp jobs: a fence forwarded here has them written.
            if let Some((t, v)) = &tl {
                t.complete(*v);
            }
            let fb = unsafe { fb.as_ref() };
            crate::stats::gpu_span(fb.GPUStartTime(), fb.GPUEndTime());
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
                    eprintln!("m4dx: GPU error {}: {} ({k} commits with errors so far)", e.code(), e.localizedDescription());
                }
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
        if !gpu_event {
            self.mtl.signalEvent_value(ProtocolObject::from_ref(&*st.timeline.0), st.next_value);
            crate::stats::count(crate::stats::SHARED_SIGNALS, 1);
        }
        st.waited = false;
        st.submitted.store(st.next_value, std::sync::atomic::Ordering::Release);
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
    /// A chunk no helper has started yet, or one that has to wait for the GPU mid-stream (DEFERRED), is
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
    fn submit_chunks(&self, streams: &[&[u8]], starts: &[usize]) -> Result<(), &'static str> {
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
        // Every context first: once a job is queued this call must not return before taking it back.
        let mut ctxs: Vec<EncodeContext> = Vec::with_capacity(ranges.len() - 1);
        while ctxs.len() < ranges.len() - 1 {
            match st.ctxs.iter().position(|(_, r)| *r <= done) {
                Some(i) => ctxs.push(st.ctxs.swap_remove(i).0),
                None => ctxs.push(EncodeContext::create(&self.device).ok_or("no encode context")?),
            }
        }
        let n = streams.len();
        let last = ranges.len() - 1;
        let jobs: Vec<Arc<ChunkJob>> = ranges[1..]
            .iter()
            .enumerate()
            .zip(ctxs)
            .map(|((k, r), ctx)| {
                let guess = st.chunk_hist.get(&(n, r.start)).cloned().unwrap_or_else(fresh);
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
                job
            })
            .collect();
        crate::stats::count(crate::stats::QUEUE_CHUNKS, jobs.len() as u64);
        crate::stats::barrier_kind("ecl", 0, 0);
        let ecl_barrier = self.ecl_barrier_wanted(&st);
        let first = fresh();
        let mut err = self.encode_chunk_here(&mut st, &streams[ranges[0].clone()], ecl_barrier, first.tail, ecl_at(first.undef, 0), false);
        let mut back: Vec<EncodeContext> = Vec::with_capacity(jobs.len());
        for (job, r) in jobs.iter().zip(&ranges[1..]) {
            let taken = {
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
            };
            let (ctx, res, ts) = match taken {
                ChunkState::Queued(ctx) => (ctx, None, None),
                ChunkState::Done(ctx, res, ts) => (ctx, Some(res), ts),
                ChunkState::Running | ChunkState::Taken => continue,
            };
            back.push(ctx);
            let Ok(prev) = err else { continue };
            // What this chunk actually starts from: the previous chunk's end state.
            let input = ChunkIn { tail: prev.tail, undef: prev.undef };
            st.chunk_hist.insert((n, r.start), input.clone());
            let here = |q: &Queue, st: &mut QueueState, input: ChunkIn| {
                q.encode_chunk_here(st, &streams[r.clone()], false, input.tail, ecl_at(input.undef, r.start), job.last)
            };
            // M4DX_TS_MODE=cpu: the chunk's timestamp work applied in queue order, if it still holds.
            let spec_ok = matches!(res, Some(Ok(_))) && !prev.carried && input == job.input && crate::timestamps::spec_apply(ts);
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
        let mut group_start = (encoders_here(), std::time::Instant::now());
        for (i, bytes) in lists.iter().enumerate() {
            let mut up = std::mem::take(&mut st.upload);
            let r = self.enc.encode_stream_carry(&mut up, &mut QueueSink { q: self, st: &mut *st }, c, bytes, Some(&mut carry), tailed.then_some(&mut tail), ecl.as_mut());
            st.upload = up;
            if crate::passlog::on() {
                crate::passlog::write(&["L s".to_string()]);
                crate::passlog::write(&crate::passlog::take());
            }
            c = r?;
            if carry.is_none() && i + 1 < lists.len() && chunk_due(group_start) {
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

    /// M4DX_ENCODE_EARLY, on the queue thread: one ExecuteCommandLists call whose lists were encoded at Close
    /// (`encs`, from the neutral start state of encoding at Close). The call's barrier goes into a prologue
    /// command buffer of its own (`ecl_barrier`, skipped when the queue is idle), then each run of lists encoded
    /// at Close is committed as it is, all its command buffers in one commit. Lists without an encode from
    /// Close (deferred, a 2nd submission), and pairs of lists where a render pass may carry from one into the
    /// next (`carry_candidate`, the G-buffer; M4DX_ENCODE_EARLY_CARRY=0 never), are encoded here as in
    /// `submit_now` (one command buffer per run, chunked commits, Carry, SyncTail, the discard state within
    /// the run). Where such a run hands over to a list encoded at Close, its open pass ends and its pending
    /// barrier (the SyncTail) is issued as an end-of-list barrier, since that list starts from Sync::default.
    fn submit_early(&self, streams: &[&[u8]], encs: Vec<Option<Arc<Encoded>>>) -> Result<(), &'static str> {
        let n = streams.len();
        crate::stats::count(crate::stats::LISTS, n as u64);
        let mut pre: Vec<bool> = (0..n).map(|i| encs.get(i).is_some_and(Option::is_some)).collect();
        if crate::encode_pool::early_carry() {
            for i in 1..n {
                if (pre[i - 1] || pre[i]) && carry_candidate(streams[i - 1], streams[i]) {
                    pre[i - 1] = false;
                    pre[i] = false;
                }
            }
        }
        for (i, &p) in pre.iter().enumerate() {
            match encs.get(i).and_then(Option::as_ref) {
                Some(e) if !p => {
                    crate::stats::count(crate::stats::EARLY_FALLBACK, 1);
                    e.discard();
                }
                None => crate::stats::count(crate::stats::EARLY_NONE, 1),
                _ => {}
            }
        }
        let mut st = self.lock_now();
        let done = st.tl.value();
        st.inflight.retain(|(_, v)| *v > done);
        crate::passlog::line(|| format!("S {:x} {}", self as *const _ as usize, COMMIT_TAG.load(std::sync::atomic::Ordering::Relaxed)));
        let mut ecl_due = self.ecl_barrier_wanted(&st);
        crate::stats::barrier_kind("ecl", 0, 0);
        let tailed = tail_wanted();
        // The barrier state handed from list to list within a run encoded here (as submit_now); None after a
        // list encoded at Close (the next list starts from Sync::default).
        let mut tail: Option<SyncTail> = tailed.then(SyncTail::default);
        let mut carry: Option<Carry> = None;
        // The discard state within a run encoded here: the call's scan; nothing known undefined at its start.
        let scan = (crate::discard::mode() != 0 && pre.iter().any(|p| !p)).then(|| crate::discard::Scan::build(streams));
        let bases = match &scan {
            Some(s) if !s.is_empty() => crate::discard::list_bases(streams),
            _ => vec![0; n],
        };
        let mut ecl: Option<crate::discard::Ecl> = None;
        let mut cb: Option<Retained<ProtocolObject<dyn MTL4CommandBuffer>>> = None;
        let mut pending: Vec<Mtl<ProtocolObject<dyn MTL4CommandBuffer>>> = Vec::new();
        let mut held: Vec<Arc<Encoded>> = Vec::new();
        let (chunk_enc, chunk_us) = crate::encode_pool::queue_chunk();
        let chunked = chunk_enc != 0 || chunk_us != 0;
        let mut chunk_start = (encoders_here(), std::time::Instant::now());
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
        for i in 0..n {
            if pre[i] {
                let e = encs[i].as_ref().expect("pre");
                let t = (!e.is_done()).then(std::time::Instant::now);
                let got = e.take();
                if let Some(t) = t {
                    crate::stats::add_time(crate::stats::EARLY_WAIT, t.elapsed().as_nanos() as u64);
                }
                if let Some((cbs, log)) = got {
                    // Hand over from a run encoded here: its open pass ends, its pending barrier is issued.
                    if let Some(c) = cb.take() {
                        if let Some(k) = carry.take() {
                            end_chunk_carry(k, &mut ecl, &c, false);
                            if crate::passlog::on() {
                                crate::passlog::write(&crate::passlog::take());
                            }
                        }
                        if let Some((after, before)) = tail.as_ref().and_then(SyncTail::barrier) {
                            encode_tail_barrier(&c, after, before);
                        }
                        crate::passlog::line(|| "U e".to_string());
                        self.end_and_commit(&mut st, &c);
                    }
                    if std::mem::take(&mut ecl_due) {
                        if let Some(p) = self.ecl_barrier(&mut st) {
                            crate::stats::count(crate::stats::EARLY_PROLOGUE, 1);
                            pending.push(p);
                        }
                    }
                    if crate::passlog::on() {
                        crate::passlog::write(&["L e".to_string()]);
                        crate::passlog::write(&log);
                    }
                    crate::stats::count(crate::stats::EARLY_LISTS, 1);
                    pending.extend(cbs);
                    held.push(e.clone());
                    tail = None;
                    ecl = None;
                    continue;
                }
                // Deferred at Close (it waits for the GPU mid-stream), failed, or already committed: encoded here.
                crate::stats::count(crate::stats::EARLY_NONE, 1);
            }
            flush(self, &mut st, &mut pending, &mut held);
            let bytes = streams[i];
            let c = match cb.take() {
                Some(c) => c,
                None => {
                    chunk_start = (encoders_here(), std::time::Instant::now());
                    let c = self.begin(&mut st).ok_or("no command buffer")?;
                    if std::mem::take(&mut ecl_due) {
                        crate::passlog::line(|| "X".to_string());
                        // M4DX_ENC_FOLD: the barrier encoder stays open for this list (as submit_lists).
                        if enc_fold() {
                            ecl_open(&c)?;
                        } else {
                            encode_ecl_barrier(&c).ok_or("no compute encoder")?;
                        }
                    }
                    c
                }
            };
            if ecl.is_none() {
                ecl = scan.as_ref().map(|s| crate::discard::Ecl { undef: crate::discard::Undef::default(), scan: s.clone(), base: bases[i] });
            }
            let mut up = std::mem::take(&mut st.upload);
            let r = self.enc.encode_stream_carry(&mut up, &mut QueueSink { q: self, st: &mut st }, c, bytes, Some(&mut carry), tailed.then_some(&mut tail), ecl.as_mut());
            st.upload = up;
            if crate::passlog::on() {
                crate::passlog::write(&["L s".to_string()]);
                crate::passlog::write(&crate::passlog::take());
            }
            let c = r?;
            // Chunked commit at a list boundary as in submit_now; not before a list encoded at Close, whose
            // hand-over needs this command buffer for the pending barrier.
            if chunked && carry.is_none() && i + 1 < n && !pre[i + 1] {
                let k = encoders_here().wrapping_sub(chunk_start.0);
                if (chunk_enc != 0 && k >= chunk_enc) || (chunk_us != 0 && chunk_start.1.elapsed().as_micros() as u64 >= chunk_us) {
                    crate::passlog::line(|| format!("U {k}"));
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
            let lists: Vec<&wire::m4dx_cmd_list> = lists.iter().filter(|l| l.data != 0 && l.size != 0).collect();
            let streams: Vec<Vec<u8>> =
                lists.iter().map(|l| unsafe { std::slice::from_raw_parts(l.data as *const u8, l.size as usize) }.to_vec()).collect();
            // M4DX_ENCODE_EARLY: the lists' encodes from Close go along (the PE side may release its handles
            // as soon as this returns).
            let encs: Vec<Option<Arc<Encoded>>> = if crate::encode_pool::early() {
                let now = std::time::Instant::now();
                lists
                    .iter()
                    .map(|l| {
                        let e = if l.enc != 0 { unsafe { crate::handles::encoded(l.enc) } } else { None };
                        if let Some(e) = &e {
                            crate::stats::add_time(crate::stats::EARLY_LATENCY, now.saturating_duration_since(e.closed).as_nanos() as u64);
                        }
                        e
                    })
                    .collect()
            } else {
                Vec::new()
            };
            if !streams.is_empty() {
                self.enqueue(DeferredOp::Submit(streams, encs));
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
        let lists = if crate::stereo_sbs::active() {
            sbs = crate::stereo_sbs::extend(self, lists);
            sbs.as_ref().map_or(lists, |e| &e.lists[..])
        } else {
            lists
        };
        if crate::stereo::hooked() {
            return self.submit_stereo(lists, one_cb);
        }
        self.submit_lists(lists, one_cb)
    }

    /// `submit_now` with M4DX_STEREO_TRACE tracing a frame or the stereo UI cut on (stereo_cut.rs): the call is
    /// split at the list boundaries where the cut wants a snapshot, with the snapshot's copy in between.
    #[cold]
    fn submit_stereo(&self, lists: &[wire::m4dx_cmd_list], one_cb: bool) -> Result<(), &'static str> {
        let streams: Vec<&[u8]> = lists
            .iter()
            .filter(|l| l.data != 0 && l.size != 0)
            .map(|l| unsafe { std::slice::from_raw_parts(l.data as *const u8, l.size as usize) })
            .collect();
        crate::stereo::on_submit(&streams);
        let Some(cuts) = crate::stereo_cut::on_submit(self as *const Queue as usize, lists) else {
            return self.submit_lists(lists, one_cb);
        };
        let mut start = 0;
        for (i, snap) in cuts {
            self.submit_lists(&lists[start..=i], one_cb)?;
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
        // M4DX_ENC_FENCE: not with parallel chunks (each helper's Encoder has its own FencePool, and its
        // fence state would cross chunk boundaries in SyncTail): the call is encoded in order here.
        if one_cb && streams.len() >= 2 && crate::encode_pool::queue_threads() > 1 && !enc_fence() {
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
            let r = self.enc.encode_stream_carry(&mut up, &mut QueueSink { q: self, st: &mut st }, c, bytes, one_cb.then_some(&mut carry), tailed.then_some(&mut tail), ecl.as_mut());
            st.upload = up;
            if crate::passlog::on() {
                crate::passlog::write(&["L s".to_string()]);
                crate::passlog::write(&crate::passlog::take());
            }
            let c = r?;
            // Chunked commit: at this list boundary (not the call's last list, and no render pass carried
            // into the next list) commit what this command buffer holds so the GPU can start on it.
            if chunked && carry.is_none() && last_list.is_some_and(|l| l > i) {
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
    let mut starts = vec![0];
    let mut acc = 0;
    for (i, s) in streams.iter().enumerate() {
        if i > 0 && acc >= target && !may_adopt_carry(s) && !may_leave_pass(streams[i - 1]) {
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

/// The list may continue the previous list's open render pass (Interp::adopt_carry): a draw comes before
/// any command other than state and barriers (anything else ends a carried pass, encode_stream_carry).
fn may_adopt_carry(mut bytes: &[u8]) -> bool {
    while bytes.len() >= size_of::<wire::m4dx_cmd_header>() {
        let h: wire::m4dx_cmd_header = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const _) };
        let size = h.size as usize;
        if size < size_of::<wire::m4dx_cmd_header>() || size > bytes.len() {
            return true;
        }
        let op = h.op as u32;
        if op == wire::M4DX_OP_DRAW || op == wire::M4DX_OP_DRAW_INDEXED {
            return true;
        }
        if !(clear_neutral(op) || op == wire::M4DX_OP_BARRIER) {
            return false;
        }
        bytes = &bytes[size..];
    }
    false
}

/// The list may end with a render pass open (one the next list could continue, Carry): its last command
/// other than state, discards and barriers is a draw. Anything else (dispatch, copy, clear, query, ...)
/// ends or follows the pass, or keeps it from carrying (can_carry).
fn may_leave_pass(mut bytes: &[u8]) -> bool {
    let mut draw = false;
    while bytes.len() >= size_of::<wire::m4dx_cmd_header>() {
        let h: wire::m4dx_cmd_header = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const _) };
        let size = h.size as usize;
        if size < size_of::<wire::m4dx_cmd_header>() || size > bytes.len() {
            return true;
        }
        let op = h.op as u32;
        if op == wire::M4DX_OP_DRAW || op == wire::M4DX_OP_DRAW_INDEXED {
            draw = true;
        } else if !(clear_neutral(op) || op == wire::M4DX_OP_BARRIER) {
            draw = false;
        }
        bytes = &bytes[size..];
    }
    draw
}

/// M4DX_ENCODE_EARLY with M4DX_TS_MODE=cpu (the default): the list writes a timestamp, resolves queries
/// (ResolveQueryData: an unpredicated buffer copy) or writes a CPU-visible buffer from the GPU. cpu mode's owed entries are looked up and recorded at
/// encode time and rely on lists being encoded in queue order (timestamps.rs), so such a list isn't encoded
/// at Close: the queue thread encodes it in order (submit_early's fallback).
pub(crate) fn early_needs_order(mut bytes: &[u8]) -> bool {
    if !crate::timestamps::cpu_mode() {
        return false;
    }
    while bytes.len() >= size_of::<wire::m4dx_cmd_header>() {
        let h: wire::m4dx_cmd_header = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const _) };
        let size = h.size as usize;
        if size < size_of::<wire::m4dx_cmd_header>() || size > bytes.len() {
            return true;
        }
        match h.op as u32 {
            wire::M4DX_OP_WRITE_QUERY => {
                let c: wire::m4dx_cmd_write_query = read_partial(&bytes[..size]);
                if c.kind == wire::M4DX_QUERY_TIMESTAMP {
                    return true;
                }
            }
            wire::M4DX_OP_COPY_BUFFER if h.flags as u32 & wire::M4DX_CMD_UNPREDICATED != 0 => return true,
            // GPU writes into CPU-visible buffers: they may land on READBACK bytes a CPU job of an earlier
            // list still writes (timestamps::supersede, which must run in queue order; tsordertest I).
            wire::M4DX_OP_COPY_BUFFER => {
                let c: wire::m4dx_cmd_copy_buffer = read_partial(&bytes[..size]);
                if unsafe { handles::buffer(c.dst) }.is_none_or(|b| b.cpu_ptr != 0) {
                    return true;
                }
            }
            wire::M4DX_OP_COPY_TEXTURE_TO_BUFFER => {
                let c: wire::m4dx_cmd_copy_buffer_to_texture = read_partial(&bytes[..size]);
                if unsafe { handles::buffer(c.src) }.is_none_or(|b| b.cpu_ptr != 0) {
                    return true;
                }
            }
            wire::M4DX_OP_WRITE_IMMEDIATE => return true,
            _ => {}
        }
        bytes = &bytes[size..];
    }
    false
}

/// M4DX_ENCODE_EARLY: the queue thread may continue a render pass from the end of `prev` into `next` (Carry):
/// `prev` may end with a pass open, `next` may adopt it, and the render targets `prev` set last are the ones
/// `next` sets before its first draw (adopt_carry compares the same record bytes).
pub(crate) fn carry_candidate(prev: &[u8], next: &[u8]) -> bool {
    if !may_leave_pass(prev) || !may_adopt_carry(next) {
        return false;
    }
    fn rts(mut bytes: &[u8], first: bool) -> Option<&[u8]> {
        let mut found = None;
        while bytes.len() >= size_of::<wire::m4dx_cmd_header>() {
            let h: wire::m4dx_cmd_header = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const _) };
            let size = h.size as usize;
            if size < size_of::<wire::m4dx_cmd_header>() || size > bytes.len() {
                return None;
            }
            let op = h.op as u32;
            if first && (op == wire::M4DX_OP_DRAW || op == wire::M4DX_OP_DRAW_INDEXED) {
                break;
            }
            if op == wire::M4DX_OP_SET_RENDER_TARGETS {
                found = Some(&bytes[..size.min(size_of::<wire::m4dx_cmd_set_render_targets>())]);
            }
            bytes = &bytes[size..];
        }
        found
    }
    match (rts(prev, false), rts(next, true)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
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
    Done(EncodeContext, Result<(Vec<Vec<Mtl<ProtocolObject<dyn MTL4CommandBuffer>>>>, Vec<String>, ChunkOut), &'static str>, Option<crate::timestamps::SpecLog>),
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
        let r = crate::stats::timed_cpu(crate::stats::QUEUE_PAR_CHUNKS, crate::stats::QUEUE_PAR_CPU, || ctx.encode_lists(&lists, self.window, self.input.tail.clone(), self.ecl.clone(), self.last));
        let ts = crate::timestamps::spec_take();
        *self.st.lock().unwrap_or_else(|e| e.into_inner()) = ChunkState::Done(ctx, r, ts);
        self.cv.notify_all();
    }
}

/// A compute encoder in `cb`, counted by source for M4DX_STATS (`cenc`).
fn new_cenc(cb: &ProtocolObject<dyn MTL4CommandBuffer>, src: &'static str) -> Option<Retained<ProtocolObject<dyn MTL4ComputeCommandEncoder>>> {
    crate::stats::enc_open(cb as *const _ as *const u8 as usize, src);
    cb.computeCommandEncoder()
}

/// The ExecuteCommandLists barrier encoder (see `Queue::ecl_barrier`), at the start of `cb`.
fn encode_ecl_barrier(cb: &ProtocolObject<dyn MTL4CommandBuffer>) -> Option<()> {
    let enc = new_cenc(cb, "ecl")?;
    enc.barrierAfterQueueStages_beforeStages_visibilityOptions(MTLStages::All, MTLStages::Dispatch | MTLStages::Blit, MTL4VisibilityOptions::Device);
    enc.barrierAfterStages_beforeQueueStages_visibilityOptions(MTLStages::Dispatch | MTLStages::Blit, MTLStages::All, MTL4VisibilityOptions::Device);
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
    enc.barrierAfterQueueStages_beforeStages_visibilityOptions(MTLStages::All, MTLStages::Dispatch | MTLStages::Blit, MTL4VisibilityOptions::Device);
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
        enc.barrierAfterStages_beforeQueueStages_visibilityOptions(MTLStages::Dispatch | MTLStages::Blit, MTLStages::All, MTL4VisibilityOptions::Device);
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
    barrier("tail", e, after, here);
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
    /// When the list was closed (M4DX_ENCODE_EARLY's Close-to-ExecuteCommandLists statistic).
    pub(crate) closed: std::time::Instant,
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
    *V.get_or_init(|| {
        std::env::var("M4DX_ENCODE_AT_SUBMIT").is_ok_and(|v| v == "1") || (crate::encode_pool::deferred_submit() && !crate::encode_pool::early())
    })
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
        Ok(r.map(|(cbs, log)| Arc::new(Encoded { st: Mutex::new(EncState::Done { cbs: Some(cbs), log }), done: std::sync::Condvar::new(), alloc: self.clone(), closed: std::time::Instant::now() })))
    }

    /// M4DX_ENCODE_ASYNC: Close copies the stream and queues it for the encode pool. The result is
    /// always a handle; a deferred or failed encode leaves it empty, and the submit encodes the list.
    pub fn encode_async(self: &Arc<Self>, bytes: &[u8]) -> Arc<Encoded> {
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        let copy = bytes.to_vec();
        crate::encode_pool::submit(|t| Arc::new(Encoded { st: Mutex::new(EncState::Queued(copy, t)), done: std::sync::Condvar::new(), alloc: self.clone(), closed: std::time::Instant::now() }))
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

    /// The encode has finished (Done), without waiting.
    fn is_done(&self) -> bool {
        matches!(&*self.st.lock().unwrap_or_else(|e| e.into_inner()), EncState::Done { .. })
    }

    /// M4DX_ENCODE_EARLY: the submit encodes this list itself; an encode no thread has started is dropped,
    /// finished command buffers are released uncommitted (a running encode finishes and is never taken).
    fn discard(&self) {
        self.cancel();
        if let EncState::Done { cbs, log } = &mut *self.st.lock().unwrap_or_else(|e| e.into_inner()) {
            *cbs = None;
            log.clear();
        }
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
            Ok(cb)
        };
        let mut sink = CollectSink { begin: &begin, window, out: Vec::new() };
        let mut log = Vec::new();
        let mut groups = Vec::new();
        let mut cur = begin()?;
        let tailed = tail.is_some();
        let mut carry: Option<Carry> = None;
        let mut group_start = (encoders_here(), std::time::Instant::now());
        for (i, bytes) in lists.iter().enumerate() {
            match enc.encode_stream_carry(up, &mut sink, cur, bytes, Some(&mut carry), tailed.then_some(&mut tail), ecl.as_mut()) {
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
            if carry.is_none() && i + 1 < lists.len() && chunk_due(group_start) {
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
}

/// Submit-time encoding: splits commit at once.
struct QueueSink<'a> {
    q: &'a Queue,
    st: &'a mut QueueState,
}

impl Sink for QueueSink<'_> {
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
    /// every write to it goes through `tset`/`tset_stride`, so M4DX_BIND_DIET can leave out rewrites
    /// of the value a slot already holds. Atomics only to keep `Encoder` Sync; one thread uses it.
    tab: [AtomicU64; TABLE_SLOTS],
    tab_stride: [AtomicU64; TABLE_SLOTS],
    /// M4DX_ENC_FENCE: fences from producer render encoders to consumer compute encoders (FencePool).
    fences: Arc<FencePool>,
}

/// Buffer slots of the argument table (MTL4ArgumentTableDescriptor maxBufferBindCount).
const TABLE_SLOTS: usize = 31;
const UNKNOWN: u64 = u64::MAX;
const NO_STRIDE: u64 = u64::MAX;

/// M4DX_STATE_DIET=1 (opt-in; supersedes #129): render state the open render encoder already has
/// (pipeline, depth-stencil, raster, depth bias, blend colour, stencil reference, viewports, scissors) is
/// not set again (research/metal_call_diet.md). Off, prepare_draw makes every call as before.
pub(crate) fn state_diet() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_STATE_DIET").is_ok_and(|v| v == "1"))
}

/// M4DX_BIND_DIET=1 (opt-in): argument-table writes of the value a slot already holds, re-binding
/// the table to an encoder it is bound to, and root-argument uploads of the bytes the previous upload
/// in the same command buffer had are left out (research/metal_call_diet.md). Metal reads the table's
/// contents at each draw and dispatch, so a table bound once per encoder sees every later write.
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
            fences: Arc::new(FencePool::new(device)),
        })
    }

    /// Writes argument-table slot `i` (and its mirror, `tab`).
    fn tset(&self, addr: u64, i: usize) {
        self.tab[i].store(addr, Relaxed);
        self.tab_stride[i].store(NO_STRIDE, Relaxed);
        unsafe { self.table.setAddress_atIndex(addr, i) };
    }

    /// `tset` that leaves out a write of the value the slot holds (M4DX_BIND_DIET). True if it held it.
    fn tset_diet(&self, addr: u64, i: usize) -> bool {
        let same = self.tab[i].load(Relaxed) == addr && self.tab_stride[i].load(Relaxed) == NO_STRIDE;
        if !(same && bind_diet()) {
            self.tset(addr, i);
        }
        same
    }

    /// A vertex-buffer slot with its attribute stride; leaves out a write of what it holds (M4DX_BIND_DIET).
    fn tset_stride_diet(&self, addr: u64, stride: u64, i: usize) -> bool {
        let same = self.tab[i].load(Relaxed) == addr && self.tab_stride[i].load(Relaxed) == stride;
        if !(same && bind_diet()) {
            self.tab[i].store(addr, Relaxed);
            self.tab_stride[i].store(stride, Relaxed);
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
        self.encode_stream_carry(up, sink, cur, bytes, None, None, None)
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
    ) -> Result<Retained<ProtocolObject<dyn MTL4CommandBuffer>>, &'static str> {
        let mut it = Interp::default();
        it.carry = carry.as_mut().and_then(|c| c.take());
        if tail.is_some() && enc_fence() {
            it.sync.fpool = Some(self.fences.clone());
        }
        if let Some(t) = tail.as_mut().and_then(|t| t.take()) {
            it.sync.adopt_tail(t);
        }
        // M4DX_ENC_FOLD: the ExecuteCommandLists barrier encoder (ecl_open) is this list's open compute encoder;
        // its end passes the wait for all earlier work on to everything after it, as encode_ecl_barrier's.
        if let Some(e) = ecl_take(&cur) {
            it.sync.producer |= MTLStages::All;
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
        // Very long command lists (vkd3d's 65536-resolve torture test) can outlast the GPU
        // watchdog in one command buffer (MTL4CommandQueueError timeout): split them between encoders.
        const RECORDS_PER_CB: u32 = 8192;
        let mut records = 0u32;
        // M4DX_STATS=2 (or M4DX_STATS_OPS=1): CPU time per opcode, from one record's start to the next.
        let timing = crate::stats::ops_enabled();
        let mut op_start: Option<(u32, std::time::Instant)> = None;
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
                if records >= RECORDS_PER_CB || !(clear_neutral(op) || op == wire::M4DX_OP_BARRIER || ts_inline) {
                    ts_carried = ts;
                    it.end_carry();
                }
            }
            if records >= RECORDS_PER_CB && it.enc.is_none() {
                it.end_compute();
                self.flush_clears(&cur, &mut it);
                cur = sink.split(&cur, false)?;
                (done, retire) = sink.window();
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
            let mut emu_indirect: Option<(*const u32, u32, u64, u32)> = None;
            it.op = h.op as u32;
            if !it.pending_clears.is_empty() && !clear_neutral(h.op as u32) {
                let keep = h.op as u32 == wire::M4DX_OP_BARRIER && {
                    let mut b = read::<wire::m4dx_cmd_barrier>(rec)?;
                    uav_barrier_resource(&mut b);
                    b.texture != 0 && !it.pending_clears.iter().any(|p| p.texture() == b.texture)
                } || (matches!(h.op as u32, wire::M4DX_OP_CLEAR_RTV | wire::M4DX_OP_CLEAR_DSV) && defer_clears());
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
                    it.draw_extra = [0; 3];
                    if self.prepare_draw(cb, &mut it, up, done, retire) {
                        if let Some(emu) = it.pipeline.as_ref().and_then(|p| p.emu) {
                            self.emu_draw(cb, &mut it, up, done, retire, emu, None, c.vertex_count, c.instance_count, c.start_vertex, c.start_instance)?;
                            bytes = &bytes[size..];
                            continue;
                        }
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
                    it.draw_extra = [ib.gpu_va, 0, 0];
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
                    if ib.gpu_va != 0 && self.prepare_draw(cb, &mut it, up, done, retire) {
                        if let Some(emu) = it.pipeline.as_ref().and_then(|p| p.emu) {
                            let indexed = Some((index_is_32(ib.format), ib.gpu_va, c.start_index, c.base_vertex as i32));
                            self.emu_draw(cb, &mut it, up, done, retire, emu, indexed, c.index_count, c.instance_count, 0, c.start_instance)?;
                            bytes = &bytes[size..];
                            continue;
                        }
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
                    let enc = self.copy_encoder(cb, &mut it, c.dst, c.src)?;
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
                    let enc = if fold {
                        if it.folds_into() {
                            fold_noted("copy_tex");
                        }
                        self.copy_encoder(cb, &mut it, c.src, c.dst)?
                    } else {
                        let enc = new_cenc(cb, "copy_tex").ok_or("no compute encoder")?;
                        if it.sync.copy_known(c.src, c.dst) {
                            crate::passlog::ev(|| "C t copy_texture n".to_string());
                            it.sync.copy(ProtocolObject::from_ref(&*enc), false);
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
                        it.occlusion_seen = true;
                        if !no_query_in_pass() && self.occlusion_in_pass(cb, &mut it, up, done, retire, &c, dst.gpu_va + c.offset) {
                            bytes = &bytes[size..];
                            continue;
                        }
                    }
                    it.end_encoder();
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
                    let counted = c.count_buffer != 0;
                    if c.max_count > 0 && (counted || !patches.is_empty()) {
                        let count_va = if counted {
                            let Some(cnt) = (unsafe { handles::buffer(c.count_buffer) }) else { return Err("bad indirect count") };
                            cnt.gpu_va + c.count_offset
                        } else {
                            0
                        };
                        it.end_encoder();
                        let k = self.device.clear.get_or_init(|| crate::clear::Kernels::new(&self.device));
                        let Ok(k) = k else { return Err("indirect kernels") };
                        let p = k.pipeline(&self.device, "indirect_multi").ok_or("indirect kernel")?;
                        let max = c.max_count as u64;
                        let (abuf, aoff) = up.scratch(&self.device, max * rec_w as u64 * 4, done, retire).ok_or("scratch")?;
                        let dst = abuf.gpuAddress() + aoff;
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
                        }
                        let mut a = Vec::with_capacity(192);
                        for v in [args.gpu_va + c.args_offset, dst, count_va, root_va, tlab_va] {
                            a.extend_from_slice(&v.to_le_bytes());
                        }
                        for v in [c.stride / 4, rec_w, c.max_count, zero, c.draw_offset / 4, counted as u32, rw, patches.len() as u32] {
                            a.extend_from_slice(&v.to_le_bytes());
                        }
                        for i in 0..8 {
                            let (s, d, w) = patches.get(i).copied().unwrap_or((0, 0, 0));
                            for v in [s, d, w, 0] {
                                a.extend_from_slice(&v.to_le_bytes());
                            }
                        }
                        let (cpu, gpu) = up.alloc(&self.device, a.len() as u64, done, retire).ok_or("upload ring")?;
                        unsafe { std::ptr::copy_nonoverlapping(a.as_ptr(), cpu, a.len()) };
                        let enc = new_cenc(cb, "ei_args").ok_or("no compute encoder")?;
                        it.sync.internal(ProtocolObject::from_ref(&*enc));
                        enc.setComputePipelineState(&p);
                        self.tset(gpu, 0);
                        enc.setArgumentTable(Some(&self.table));
                        enc.dispatchThreads_threadsPerThreadgroup(MTLSize { width: c.max_count as _, height: 1, depth: 1 }, MTLSize { width: 64, height: 1, depth: 1 });
                        enc.endEncoding();
                        (base, stride) = (dst, rec_w as u64 * 4);
                        src = (abuf.clone(), aoff);
                    }
                    if c.kind == wire::M4DX_INDIRECT_DISPATCH {
                        it.end_render();
                        // M4DX_PSO_DEFER: `get` waits for the compile; a failed one drops the dispatches.
                        if let Some(p) = it.compute.clone().filter(|p| !p.skip && c.max_count > 0 && p.state.get().is_some()) {
                            // M4DX_UAV_RESOURCE: per-command root arguments may bind other UAVs: any.
                            let uav = it.sync.uav_res_on().then(|| if tlabs.is_some() { vec![crate::uavres::ANY] } else { uav_keys(&p.uav, &it.root[1]) });
                            if let Some(k) = &uav {
                                it.sync.uav_before_dispatch(p.uav.writes, k);
                                if it.sync.rd_on() {
                                    let mut reads = if tlabs.is_some() { vec![crate::uavres::ANY] } else { uav_keys(&p.rd, &it.root[1]) };
                                    reads.extend(crate::uavres::buffer_key(args.gpu_va + c.args_offset));
                                    if counted {
                                        reads.extend(unsafe { handles::buffer(c.count_buffer) }.and_then(|b| crate::uavres::buffer_key(b.gpu_va + c.count_offset)));
                                    }
                                    it.sync.rd_dispatch(if p.uav.access { k } else { &[] }, p.uav.writes, &reads);
                                }
                            }
                            // All the commands in one compute encoder, like consecutive Dispatch calls
                            // (D3D12 doesn't order them either). One encoder per command made
                            // vkd3d's test_execute_indirect_state_predication (~800k dispatches in
                            // a list) overrun the GPU watchdog.
                            let enc = match &it.cenc {
                                Some(e) => {
                                    let e = e.clone();
                                    it.sync.app_continue(ProtocolObject::from_ref(&*e), None);
                                    it.pl_cops += 1;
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
                            if let Some(k) = &uav {
                                if p.uav.access {
                                    it.sync.uav_note(MTLStages::Dispatch, p.uav.writes, k);
                                }
                            }
                            enc.setComputePipelineState(p.state.get().unwrap());
                            it.cpso = None;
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
                        if n > 0 && bytes_n <= UPLOAD_CHUNK {
                            let (cpu, _) = up.alloc(&self.device, bytes_n, done, retire).ok_or("upload ring")?;
                            let (chunk, off) = up.last();
                            let enc = new_cenc(cb, "ei_emu").ok_or("no compute encoder")?;
                            it.sync.internal(ProtocolObject::from_ref(&*enc));
                            unsafe { enc.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(&src.0, src.1 as _, &chunk, off as _, bytes_n as _) };
                            enc.endEncoding();
                            emu_indirect = Some((cpu as *const u32, n, stride, c.kind));
                        }
                    } else if {
                        let indexed = if c.kind == wire::M4DX_INDIRECT_DRAW_INDEXED { it.ib.gpu_va } else { 0 };
                        let count = if counted { unsafe { handles::buffer(c.count_buffer) }.map_or(0, |b| b.gpu_va + c.count_offset) } else { 0 };
                        it.draw_extra = [args.gpu_va + c.args_offset, count, indexed];
                        it.rr_any_args = tlabs.is_some();
                        let ok = self.prepare_draw(cb, &mut it, up, done, retire);
                        it.rr_any_args = false;
                        ok
                    } {
                        crate::calls::n(crate::calls::K::DrawIndirect, c.max_count as u64);
                        // M4DX_UAV_RESOURCE: per-command root arguments may bind other UAVs: any.
                        if tlabs.is_some() && it.sync.uav_res_on() {
                            if let Some(p) = it.pipeline.clone().filter(|p| p.uav_access) {
                                if p.geo_uav_access {
                                    it.sync.uav_note(MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh, p.uav_geo.writes, &[crate::uavres::ANY]);
                                }
                                it.sync.uav_note(MTLStages::Fragment, p.uav_geo.writes || p.uav_ps.writes, &[crate::uavres::ANY]);
                            }
                        }
                        let enc = it.enc.as_ref().unwrap();
                        let ib = it.ib;
                        for i in 0..c.max_count as u64 {
                            if let Some((t, ts)) = tlabs {
                                self.tset(t + i * ts, 2);
                                enc.setArgumentTable_atStages(&self.table, MTLRenderStages::Vertex | MTLRenderStages::Fragment);
                            }
                            let at = base + i * stride;
                            if c.kind == wire::M4DX_INDIRECT_DRAW_INDEXED {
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
                        let r = &mut it.root[which];
                        for &(_, d, w) in &patches {
                            let (s, e) = (d as usize * 4, (d + w) as usize * 4);
                            r.data[s..e].fill(0);
                        }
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
                    // A uint clear of a float texture whose bits must stay exact: write the packed texel
                    // through an integer alias view of the cleared mip and slices.
                    let mut skip = false;
                    if let (Some(t), 2 | 4 | 8) = (tex.as_deref(), c.elem_bytes) {
                        let fmt = match c.elem_bytes {
                            2 => MTLPixelFormat::R16Uint,
                            4 => MTLPixelFormat::R32Uint,
                            _ => MTLPixelFormat::RG32Uint,
                        };
                        let layers = t.mtl.arrayLength() as u32 * if matches!(t.ty, MTLTextureType::TypeCube | MTLTextureType::TypeCubeArray) { 6 } else { 1 };
                        let first = c.first_slice.min(layers.max(1) - 1);
                        let n = if c.slices == 0 { layers.max(1) - first } else { c.slices.min(layers.max(1) - first) };
                        let ty = crate::device::view_mtl_type(c.view_type).unwrap_or(t.ty);
                        let ty = if matches!(ty, MTLTextureType::TypeCube | MTLTextureType::TypeCubeArray) { MTLTextureType::Type2DArray } else { ty };
                        let v = if !t.mtl.usage().contains(MTLTextureUsage::PixelFormatView) {
                            // M4DX_TEX_USAGE_NARROW: no alias view without PixelFormatView; copy the
                            // packed texels in from a buffer instead (just as bit-exact).
                            it.end_compute();
                            self.clear_uav_staged(cb, &mut it.sync, up, done, retire, t, &c, first, n.max(1))?;
                            skip = true;
                            None
                        } else { unsafe {
                            t.mtl.newTextureViewWithPixelFormat_textureType_levels_slices(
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
                    let enc = cb.renderCommandEncoderWithDescriptor(&rp).ok_or("no resolve encoder")?;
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
                wire::M4DX_OP_SET_INDEX_BUFFER => it.ib = read::<wire::m4dx_cmd_set_index_buffer>(rec)?,
                wire::M4DX_OP_SET_ROOT_SIGNATURE => {
                    let c = read::<wire::m4dx_cmd_root_handle>(rec)?;
                    let rs = unsafe { handles::rootsig(c.handle) };
                    let r = &mut it.root[(c.compute != 0) as usize];
                    // D3D12 leaves root arguments undefined after a root signature change, but
                    // native drivers keep each argument whose parameter has the same type in both
                    // (constants: the values both hold), and apps rely on it (vkd3d-proton
                    // test_update_descriptor_tables_after_root_signature_change,
                    // test_uninit_root_parameters).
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
                    let bytes: Vec<u8> = c.values[..n].iter().flat_map(|v| v.to_le_bytes()).collect();
                    it.root[(c.compute != 0) as usize].write(c.index, c.offset * 4, &bytes);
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
                        let enc = if unpredicated { self.transfer_encoder(cb, &mut it)? } else { self.copy_encoder(cb, &mut it, c.src, c.dst)? };
                        unsafe { enc.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(&s.mtl, c.src_offset as _, &d.mtl, c.dst_offset as _, c.size as _) };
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
                    let enc = if scratch.is_some() { self.transfer_encoder(cb, &mut it)? } else { self.copy_encoder(cb, &mut it, c.src, c.dst)? };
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
                    let mut c = read::<wire::m4dx_cmd_barrier>(rec)?;
                    // A UAV barrier naming its resource (wire v33) goes on as one without (texture 0) to
                    // everything but M4DX_UAV_RESOURCE's Sync::uav_barrier_on.
                    let uav_res = uav_barrier_resource(&mut c);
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
                    if it.rebound && it.rts.as_ref().is_some_and(|r| binds(r, c.texture)) {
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
                    let recent = it.sync.geo_recent;
                    if uav_res != 0 && it.sync.uav_res_on() {
                        it.sync.uav_barrier_on(uav_res);
                    } else {
                        it.sync.barrier(c.texture, c.state_before, c.state_after);
                    }
                    if hold && it.sync.geo_recent != recent {
                        it.hold_uav = true;
                        it.in_pass_due = true;
                        it.sync.geo_recent = recent;
                        crate::passlog::ev(|| "h".to_string());
                    } else if it.enc.is_some() {
                        let split = it.inpass_split();
                        if it.sync.in_pass(ProtocolObject::from_ref(&**it.enc.as_ref().unwrap()), split) {
                            it.inpass_kept("b");
                            it.in_pass_due = false;
                        } else {
                            it.end_render();
                        }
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
                wire::M4DX_OP_NOP => {}
                _ => return Err("unknown command"),
            }
            if let Some((ptr, n, stride, kind)) = emu_indirect {
                cur = sink.split(&cur, true)?;
                (done, retire) = sink.window();
                let emu = it.pipeline.as_ref().and_then(|p| p.emu);
                for i in 0..n as usize {
                    let w = |k: usize| unsafe { std::ptr::read_volatile((ptr as *const u8).add(i * stride as usize + k * 4) as *const u32) };
                    let Some(emu) = emu else { break };
                    if !self.prepare_draw(&cur, &mut it, up, done, retire) {
                        break;
                    }
                    if kind == wire::M4DX_INDIRECT_DRAW_INDEXED {
                        let ib = it.ib;
                        let indexed = Some((index_is_32(ib.format), ib.gpu_va, w(2), w(3) as i32));
                        self.emu_draw(&cur, &mut it, up, done, retire, emu, indexed, w(0), w(1), 0, w(4))?;
                    } else {
                        self.emu_draw(&cur, &mut it, up, done, retire, emu, None, w(0), w(1), w(2), w(3))?;
                    }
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
            }
            it.undef.after_op(h.op as u32, rec);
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
        it.end_carry();
        if let Some(slot) = carry {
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
                    let mut k = Sync { pending: [None, None], geo_wait: MTLStages::empty(), uav_access: MTLStages::empty(), rr: it.sync.rr, uav_log: Vec::new(), ..Sync::default() };
                    k.producer = std::mem::replace(&mut it.sync.producer, MTLStages::empty());
                    k.geo_pass = std::mem::take(&mut it.sync.geo_pass);
                    k.geo_drawn = std::mem::take(&mut it.sync.geo_drawn);
                    // M4DX_RENDER_DEPS: the encoder's own state (Dispatch waits taken, diagnostics).
                    k.rd.enc = it.sync.rd.enc;
                    k.rd.enc_shadow = std::mem::take(&mut it.sync.rd.enc_shadow);
                    k.rd.freed = it.sync.rd.freed;
                    k.fpool = it.sync.fpool.clone();
                    k.fcur = it.sync.fcur.take();
                    k.fcur_att = std::mem::take(&mut it.sync.fcur_att);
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
                    draws: it.pl_draws,
                    dstore: std::mem::take(&mut it.dstore),
                });
                crate::passlog::ev(|| "k".to_string());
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
        if !(tail.is_some() && list_carry()) {
            it.sync.uav_flush_war();
        }
        if let Some(slot) = tail {
            *slot = Some(it.sync.take_tail());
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
        let Some(enc) = cb.renderCommandEncoderWithDescriptor(&rp) else { return };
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
            (p, Some(ds), c.stencil, crate::clear::rect_args([0.0; 4], false, c.depth))
        };
        let (cpu, gpu) = up.alloc(&self.device, args.len() as u64, done, retire).ok_or("upload ring")?;
        unsafe { std::ptr::copy_nonoverlapping(args.as_ptr(), cpu, args.len()) };
        crate::stats::enc_open(cb as *const _ as *const u8 as usize, "R");
        let Some(enc) = cb.renderCommandEncoderWithDescriptor(&rp) else { return Ok(()) };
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
        let Some(enc) = cb.renderCommandEncoderWithDescriptor(&rp) else { return Ok(()) };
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
        let Some(enc) = cb.renderCommandEncoderWithDescriptor(&rp) else { return };
        crate::passlog::ev(|| format!("K d {:x}:{}:{}:{} {}x{} f{}", c.texture, c.mip, c.slice, tex.mtl.pixelFormat().0, tex.width >> c.mip, tex.height >> c.mip, c.flags));
        sync.pass(ProtocolObject::from_ref(&*enc), &[c.texture]);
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
        // M4DX_UAV_RESOURCE: the UAVs it may access; it waits for earlier reads of those it may write
        // that a UAV barrier on them left to later writers (Sync::uav_war).
        let uav = it.sync.uav_res_on().then(|| uav_keys(&p.uav, &it.root[1]));
        if let Some(k) = &uav {
            it.sync.uav_before_dispatch(p.uav.writes, k);
            // M4DX_RENDER_DEPS: what render work after a barrier may have to wait for.
            if it.sync.rd_on() {
                let reads = uav_keys(&p.rd, &it.root[1]);
                it.sync.rd_dispatch(if p.uav.access { k } else { &[] }, p.uav.writes, &reads);
            }
        }
        // Consecutive dispatches share one compute encoder (MTL4 runs them concurrently unless a
        // barrier says otherwise; D3D12 orders them only through barriers too). A queue barrier
        // inside the encoder also orders the dispatches before it in this encoder.
        let access = dispatch_overlap().then(|| dispatch_access(&p, &it.root[1]));
        let enc = match &it.cenc {
            Some(e) => {
                let e = e.clone();
                it.sync.app_continue(ProtocolObject::from_ref(&*e), access.as_ref());
                it.pl_cops += 1;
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
        if let Some(k) = &uav {
            if p.uav.access {
                it.sync.uav_note(MTLStages::Dispatch, p.uav.writes, k);
            }
        }
        if uav.is_some() && p.srv.access && crate::passlog::on() {
            // Diagnostics: the SRVs it reads (tools: transitions that a per-resource rule could skip).
            let k = uav_keys(&p.srv, &it.root[1]);
            crate::passlog::ev(|| format!("s {}", k.iter().map(|k| format!("{k:x}")).collect::<Vec<_>>().join(" ")));
        }
        crate::passlog::ev(|| format!("D {:x} {}", p.hash, c.x as u64 * c.y as u64 * c.z as u64));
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
        let (cpu, gpu) = up.alloc(&self.device, VIS_SLOTS * 8, done, retire).ok_or("upload ring")?;
        unsafe { std::ptr::write_bytes(cpu, 0, (VIS_SLOTS * 8) as usize) };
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
        // Ops this call adds: one add per active query, plus a zero or a bool.
        let need = it.occlusion.len() as u32 + 1;
        if it.qops.as_ref().map_or(0, |q| q.n) + need > QOPS_CAP {
            return false;
        }
        if it.qops.is_none() {
            let k = self.device.clear.get_or_init(|| crate::clear::Kernels::new(&self.device));
            let Ok(k) = k else { return false };
            let Some(pso) = k.pipeline(&self.device, "query_ops") else { return false };
            let bytes = 16 + 24 * QOPS_CAP as u64;
            let Some((cpu, gpu)) = up.alloc(&self.device, bytes, done, retire) else { return false };
            unsafe {
                std::ptr::copy_nonoverlapping((gpu + 16).to_le_bytes().as_ptr(), cpu, 8);
                std::ptr::write_bytes(cpu.add(8), 0, 8);
            }
            it.qops = Some(QueryOps { cb: cb.retain(), pso, table: self.table.0.clone(), cpu, gpu, n: 0 });
        }
        let q = it.qops.as_mut().unwrap();
        if let Some((_, _, seg)) = it.visibility.take() {
            for &a in &it.occlusion {
                q.push(1, 8, seg, a);
            }
        }
        match c.kind {
            wire::M4DX_QUERY_OCCLUSION_BEGIN => {
                q.push(0, (c.size.clamp(8, 256) & !7) as u32, slot, 0);
                if !it.occlusion.contains(&slot) {
                    it.occlusion.push(slot);
                }
            }
            _ => {
                it.occlusion.retain(|&a| a != slot);
                if c.kind == wire::M4DX_QUERY_BINARY_END {
                    q.push(2, 8, slot, 0);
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

    /// A compute encoder for a copy (or a copy's fix-up kernel): the open one of consecutive
    /// dispatches/copies, or a new one. Copies stay fully ordered (Sync::transfer); between work in
    /// one encoder that takes an encoder barrier as well, not a new encoder.
    fn transfer_encoder(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp) -> Result<Retained<ProtocolObject<dyn MTL4ComputeCommandEncoder>>, &'static str> {
        self.copy_encoder(cb, it, 0, 0)
    }

    /// `transfer_encoder` for a blit copy reading resource `src` and writing `dst` (handles as in the
    /// D3D12 barriers): with M4DX_COPY_NARROW and both in copy states by recorded barriers, it takes
    /// Sync::copy instead of a full barrier on both sides.
    fn copy_encoder(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp, src: u64, dst: u64) -> Result<Retained<ProtocolObject<dyn MTL4ComputeCommandEncoder>>, &'static str> {
        if it.sync.copy_known(src, dst) {
            if let Some(e) = &it.cenc {
                let e = e.clone();
                crate::passlog::ev(|| format!("T {} n", crate::stats::pass_end_name(it.op)));
                it.sync.copy(ProtocolObject::from_ref(&*e), true);
                it.pl_cops += 1;
                it.cpso = None;
                return Ok(e);
            }
            let e = new_cenc(cb, "copy_n").ok_or("no compute encoder")?;
            crate::passlog::ev(|| format!("C t {} n", crate::stats::pass_end_name(it.op)));
            it.pl_cops = 1;
            it.sync.copy(ProtocolObject::from_ref(&*e), false);
            it.cenc = Some(e.clone());
            it.ctab_bound = false;
            it.cpso = None;
            return Ok(e);
        }
        if let Some(e) = &it.cenc {
            let e = e.clone();
            crate::passlog::ev(|| format!("T {}", crate::stats::pass_end_name(it.op)));
            it.sync.transfer_continue(ProtocolObject::from_ref(&*e));
            it.pl_cops += 1;
            it.cpso = None;
            return Ok(e);
        }
        let e = new_cenc(cb, "copy").ok_or("no compute encoder")?;
        crate::passlog::ev(|| format!("C t {}", crate::stats::pass_end_name(it.op)));
        it.pl_cops = 1;
        it.sync.transfer(ProtocolObject::from_ref(&*e));
        it.cenc = Some(e.clone());
        it.ctab_bound = false;
        it.cpso = None;
        Ok(e)
    }

    /// An emulated draw (prepare_draw done), plus stream output's bookkeeping. SV_PrimitiveID
    /// restarts per instance and the GS can't see the instance, so instanced SO draws set the
    /// info buffer's instanced flag: the GS then takes primitive slots from an atomic counter.
    #[allow(clippy::too_many_arguments)]
    fn emu_draw(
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
        let args = crate::so::update_args(filled, size, so.strides, prims, so.verts, mask, it.so_info_gpu, it.so_stats_gpu);
        let (cpu, gpu) = up.alloc(&self.device, args.len() as u64, done, retire).ok_or("upload ring")?;
        unsafe { std::ptr::copy_nonoverlapping(args.as_ptr(), cpu, args.len()) };
        let enc = new_cenc(cb, "so_update").ok_or("no compute encoder")?;
        it.sync.internal(ProtocolObject::from_ref(&*enc));
        enc.setComputePipelineState(k.update());
        self.tset(gpu, 0);
        enc.setArgumentTable(Some(&self.table));
        enc.dispatchThreadgroups_threadsPerThreadgroup(MTLSize { width: 1, height: 1, depth: 1 }, MTLSize { width: 1, height: 1, depth: 1 });
        enc.endEncoding();
        Ok(())
    }

    /// Binds descriptor heaps and a fresh copy of the root arguments (`which`: 0 graphics, 1 compute).
    /// M4DX_BIND_DIET: slots that hold these values already aren't written again, and root arguments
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
            // test_nop_tessellation_shaders reading tessellation factors from root constants).
            if which == 0 {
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
            att.setTexture(Some(&tex.attachment(v.format)));
            att.setLevel(v.mip as _);
            set_layer(&att, &tex, v.slice);
            att.setLoadAction(MTLLoadAction::Load);
            att.setStoreAction(MTLStoreAction::Store);
            // Contents undefined since a DiscardResource (or aliasing barrier): nothing to load.
            if !it.undef.is_empty() {
                let src = it.undef.undefined(v.texture, v.mip, v.slice, v.slices, 1);
                if src != 0 {
                    if !crate::discard::force_load() {
                        att.setLoadAction(MTLLoadAction::DontCare);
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
            w = w.min(tex.width >> v.mip);
            h = h.min(tex.height >> v.mip);
        }
        if rts.has_depth != 0 {
            if let Some(tex) = unsafe { handles::texture(rts.depth.texture) } {
                let da = rp.depthAttachment();
                da.setTexture(Some(&tex.mtl));
                da.setSlice(rts.depth.slice as _);
                layers = layers.min(rts.depth.slices.max(1));
                da.setLoadAction(MTLLoadAction::Load);
                da.setStoreAction(MTLStoreAction::Store);
                let has_stencil = tex.mtl.pixelFormat() == MTLPixelFormat::Depth32Float_Stencil8;
                ds_bound = (true, has_stencil);
                if has_stencil {
                    let sa = rp.stencilAttachment();
                    sa.setTexture(Some(&tex.mtl));
                    sa.setSlice(rts.depth.slice as _);
                    sa.setLoadAction(MTLLoadAction::Load);
                    sa.setStoreAction(MTLStoreAction::Store);
                }
                // Undefined planes (DiscardResource / aliasing barrier): nothing to load. The depth
                // attachment is always level 0 here, so only views of mip 0 qualify (and a view of
                // another mip writes level 0 too).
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
                    it.undef.written(d.texture, 0, d.slice, d.slices, planes);
                    if d.mip != 0 {
                        it.undef.written(d.texture, d.mip, d.slice, d.slices, planes);
                    }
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
                w = w.min(tex.width);
                h = h.min(tex.height);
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
        let Some(enc) = cb.renderCommandEncoderWithDescriptor(&rp) else { return false };
        if let Some(t) = t {
            crate::stats::op_time(crate::stats::OP_RENDER_OPEN, t.elapsed().as_nanos() as u64);
        }
        if crate::passlog::on() {
            let mut l = format!("R {w} {h}");
            let la = |a: MTLLoadAction| match a { MTLLoadAction::Load => "L", MTLLoadAction::Clear => "C", _ => "D" };
            let sa = |a: MTLStoreAction| match a { MTLStoreAction::Store => "S", MTLStoreAction::Unknown => "?", _ => "D" };
            for i in 0..8 {
                let att = unsafe { rp.colorAttachments().objectAtIndexedSubscript(i) };
                if let Some(t) = att.texture() {
                    let tex = if i < rts.count.min(8) as usize && mask & (1 << i) != 0 { rts.rt[i].texture } else { 0 };
                    l += &format!(" c{i}:{tex:x}:{}:{}:{}:{}{}", att.level(), att.slice() + att.depthPlane(), t.pixelFormat().0, la(att.loadAction()), sa(att.storeAction()));
                }
            }
            let da = rp.depthAttachment();
            if let Some(t) = da.texture() {
                l += &format!(" d:{:x}:{}:{}:{}:{}{}", rts.depth.texture, da.level(), da.slice(), t.pixelFormat().0, la(da.loadAction()), sa(da.storeAction()));
            }
            let st = rp.stencilAttachment();
            if st.texture().is_some() {
                l += &format!(" s:{}{}", la(st.loadAction()), sa(st.storeAction()));
            }
            if it.rts.as_ref().is_some_and(|r| r.has_depth & 6 != 0) {
                l += " ro";
            }
            crate::passlog::ev(|| l);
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
    /// next encoder (timestamps::inline). False: no GPU timestamps (the caller's fallback).
    fn stamp_inline(&self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, it: &mut Interp, dst: &Arc<crate::device::Buffer>, offset: u64) -> Result<bool, &'static str> {
        use crate::timestamps::InlineEnc;
        let Ok(ts) = self.device.timestamps.get_or_init(|| crate::timestamps::Timestamps::new(&self.device)) else {
            it.end_carry();
            return Ok(false);
        };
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
            if k.geo_uav || !it.sync.in_pass(e, inpass_split() && k.uav) {
                crate::passlog::ev(|| format!("Kx uav geo={}", k.geo_uav));
                return false;
            }
            if it.sync.inpass_rr && k.uav_any {
                crate::stats::count(crate::stats::INPASS_UAV, 1);
                crate::passlog::ev(|| format!("j c {} {} {} {}", k.uav as u8, k.uav_any as u8, k.geo_access as u8, k.draws));
            }
            if uav_only && !k.geo_access && uav_in_pass() {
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
            it.sync.carry_in(e);
        }
        let mut k = it.carry.take().unwrap();
        it.sync.producer |= k.sync.producer;
        it.sync.geo_pass |= k.sync.geo_pass;
        it.sync.rd.enc |= k.sync.rd.enc;
        it.sync.rd.enc_shadow |= k.sync.rd.enc_shadow;
        it.sync.rd.freed += k.sync.rd.freed;
        if let Some(f) = k.sync.fcur.take() {
            it.sync.fcur = Some(f);
        }
        for a in attachments(it.rts.as_ref()) {
            if a != 0 && !it.sync.attachments.contains(&a) {
                it.sync.attachments.push(a);
            }
        }
        it.sync.note_writes(&attachments(it.rts.as_ref()));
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
        // The list set the same render targets again: a barrier on one of them ends the pass.
        it.rebound = true;
        it.pl_draws = k.draws;
        it.dstore = k.dstore;
        crate::stats::count(crate::stats::PASS_CARRIED, 1);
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
        if it.enc.is_some() && it.hold_uav && p.geo_uav_access {
            it.op = wire::M4DX_OP_BARRIER;
            it.end_render();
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
        if it.enc.is_none() {
            it.end_compute();
            if self.prepare_pass_visibility(cb, it, up, done, retire).is_err() {
                return false;
            }
        }
        if it.enc.is_none() && !self.begin_render(cb, it) {
            return false;
        }
        it.pl_draws += 1;
        it.pass_uav |= p.writes_uavs;
        it.pass_geo_uav |= p.geo_writes_uavs;
        it.sync.note_draw_uavs(p.geo_uav_access, p.uav_access);
        it.pass_geo_access |= p.geo_uav_access;
        if crate::passlog::on() && p.uav_access {
            crate::passlog::ev(|| format!("Du {:016x} {:016x} {} {} {}", p.shader_hashes[0], p.shader_hashes[1], p.geo_uav_access as u8, p.geo_writes_uavs as u8, p.writes_uavs as u8));
        }
        it.pass_uav_any |= p.uav_access;
        if it.sync.uav_res_on() && p.uav_access {
            // M4DX_UAV_RESOURCE: which UAVs. The pixel stage's entry covers the vertex-side UAVs too, as
            // note_draw_uavs counts the fragment stage for any of them.
            let (hash, data) = it.root[0].sig.as_ref().map_or((0, &[][..]), |s| (s.ir.1, &it.root[0].data[..]));
            let mut g = Vec::new();
            crate::uavres::resolve(&p.uav_geo, hash, data, &mut g);
            let mut f = g.clone();
            crate::uavres::resolve(&p.uav_ps, hash, data, &mut f);
            if p.geo_uav_access {
                it.sync.uav_note(MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh, p.uav_geo.writes, &g);
            }
            it.sync.uav_note(MTLStages::Fragment, p.uav_geo.writes || p.uav_ps.writes, &f);
        }
        if it.sync.rd.enc_shadow || it.sync.rd_pending() {
            // M4DX_RENDER_DEPS: what the draw may read and write, by stage group.
            let (geo, ps) = if it.sync.rd_pending() { rd_draw_keys(it, &p) } else { Default::default() };
            let enc = it.enc.clone().unwrap();
            let geometry = MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh;
            it.sync.rd_draw(ProtocolObject::from_ref(&*enc), &[(&geo.0, &geo.1, geometry | MTLStages::Fragment), (&ps.0, &ps.1, MTLStages::Fragment)]);
        }
        let t_state = crate::stats::ops_enabled().then(std::time::Instant::now);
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
        // m4dx_cmd_set_render_targets.has_depth bits 1-2: the DSV's read-only depth/stencil flags.
        let ro = it.rts.as_ref().map_or(0, |r| (r.has_depth >> 1) & 3) as usize;
        // A pipeline created with DSVFormat UNKNOWN takes the bound DSV's format (a variant).
        let variant = p.depth_variants.as_ref().and_then(|v| {
            let r = it.rts.as_ref().filter(|r| r.has_depth & 1 != 0)?;
            let f = unsafe { handles::texture(r.depth.texture) }?.mtl.pixelFormat();
            Some((v.state(&self.device, f)?, v.depth_stencil[ro].as_ref()))
        });
        // Render state, in the same order as always. M4DX_STATE_DIET=1 leaves out what the open render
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
            if sd {
                // Keeps the pipeline (and its variants) alive, so `pso`/`dss` can't come back as another's.
                sh.keep = Some(p.clone());
            }
        }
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
        let n_rects = match &it.scissors {
            Some(s) => {
                let n = s.count.clamp(1, 16) as usize;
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
            None => 1,
        };
        let same = track && same_bytes(&mut it.rshadow.scissors, &rects[..n_rects]);
        crate::calls::set(crate::calls::K::Scissors, same);
        if !(same && sd) {
            unsafe { enc.setScissorRects_count(std::ptr::NonNull::new(rects.as_mut_ptr()).unwrap(), n_rects) };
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
            for (i, vb) in it.vbs.iter().enumerate().take(MAX_VERTEX_BUFFERS) {
                if vb.gpu_va != 0 {
                    crate::calls::set(crate::calls::K::TableVb, self.tset_stride_diet(vb.gpu_va, vb.stride as u64, VERTEX_BUFFER_BASE + i));
                }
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

    /// Binds `table` to the open render encoder at `stages`; M4DX_BIND_DIET leaves out a bind the
    /// encoder has already (Metal reads the table's contents at each draw).
    fn bind_render_table(&self, it: &mut Interp, stages: MTLRenderStages) {
        let same = it.tab_bound & stages.0 == stages.0;
        crate::calls::set(crate::calls::K::BindRender, same);
        if !(same && bind_diet()) {
            it.enc.as_ref().unwrap().setArgumentTable_atStages(&self.table, stages);
            it.tab_bound |= stages.0;
        }
    }

    /// Binds `table` to the open compute encoder (`it.cenc`), unless it is bound already (M4DX_BIND_DIET).
    fn bind_compute_table(&self, it: &mut Interp, enc: &ProtocolObject<dyn MTL4ComputeCommandEncoder>) {
        crate::calls::set(crate::calls::K::BindCompute, it.ctab_bound);
        if !(it.ctab_bound && bind_diet()) {
            enc.setArgumentTable(Some(&self.table));
            it.ctab_bound = true;
        }
    }
}

/// Occlusion segment slots per visibility region (8 bytes each).
const VIS_SLOTS: u64 = 128;
/// Deferred occlusion operations per render pass (clear.rs `query_ops`; 24 bytes each).
const QOPS_CAP: u32 = 128;

/// Occlusion-query work recorded while a render pass stays open, run by `query_ops` when the
/// pass ends: a 16-byte header (ops address, count) followed by the ops, in upload memory.
struct QueryOps {
    cb: Retained<ProtocolObject<dyn MTL4CommandBuffer>>,
    pso: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    table: Retained<ProtocolObject<dyn MTL4ArgumentTable>>,
    cpu: *mut u8,
    gpu: u64,
    n: u32,
}

impl QueryOps {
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
enum PendingClear {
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
    so_stats: Option<(Retained<ProtocolObject<dyn MTLBuffer>>, u64)>,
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
    /// Render stages (MTLRenderStages bits) the open render encoder has `Encoder::table` bound at, and
    /// whether the open compute encoder has it (M4DX_BIND_DIET; reset when an encoder opens).
    tab_bound: usize,
    ctab_bound: bool,
    /// QueryOps wrote slot 0 of the same table behind `Encoder::tset`'s back.
    tab0_clobbered: bool,
    /// The last root-argument upload per kind (M4DX_BIND_DIET reuses it for the same bytes in the
    /// same command buffer; M4DX_STATS_CALLS counts such uploads).
    root_up: [RootUpload; 2],
    /// M4DX_STATS_CALLS: render state set on the open render encoder, to count redundant sets.
    rshadow: RenderShadow,
    /// The pipeline whose state the open compute encoder has set by encode_dispatch (None after any
    /// other compute pipeline state was set on it).
    cpso: Option<Arc<ComputePipeline>>,
    /// M4DX_ENC_FOLD: the open compute encoder is the ExecuteCommandLists barrier's (ecl_open).
    ecl_cenc: bool,
    /// M4DX_TS_INLINE: a timestamp went into the open ExecuteCommandLists encoder, which stayed open (stamp_inline).
    ecl_stamped: bool,
    /// M4DX_RENDER_DEPS: GPU addresses the next draw reads besides its bindings (index buffer, indirect
    /// arguments and count; 0: none).
    draw_extra: [u64; 3],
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
    draws: u32,
    /// Interp::dstore.
    dstore: Vec<crate::discard::PendingStore>,
}

impl Carry {
    /// Ends the pass as the list that opened it would have, at `pos` of `scan` (discard store actions).
    fn end(mut self, scan: &crate::discard::Scan, pos: u32, undef: &mut crate::discard::Undef) {
        crate::stats::pass_end(crate::stats::PASS_END_LIST);
        crate::passlog::ev(|| format!("r {} {}", self.draws, crate::stats::pass_end_name(crate::stats::PASS_END_LIST)));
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
        if let Some(k) = self.carry.take() {
            let tail = k.sync.tail();
            k.end(&self.scan, self.pos, &mut self.undef);
            self.sync.inherit(tail);
        }
    }

    /// The open render pass may stay open for the next list (Carry): no pending clears, occlusion or
    /// visibility state, attachments from render targets, and the default barrier modes.
    fn can_carry(&self) -> bool {
        static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *OFF.get_or_init(|| std::env::var("M4DX_PASS_CARRY").is_ok_and(|v| v == "0")) {
            return false;
        }
        let has_att = self.pass_mask & 0xff != 0 || self.rts.as_ref().is_some_and(|r| r.has_depth & 1 != 0);
        self.enc.is_some()
            && self.cenc.is_none()
            && !self.in_pass_due
            && has_att
            && self.pending_clears.is_empty()
            && self.qops.is_none()
            && !self.pass_vis
            && self.visibility.is_none()
            && !self.occlusion_seen
            && !list_sync_full()
            && barrier_mode() <= 1
    }

    fn end_render(&mut self) {
        self.rebound = false;
        self.in_pass_due = false;
        if std::mem::take(&mut self.hold_uav) {
            self.sync.geo_wait |= state_stages(0x8);
        }
        if let Some(e) = self.enc.take() {
            crate::stats::pass_end(self.op);
            crate::passlog::ev(|| format!("r {} {}", self.pl_draws, crate::stats::pass_end_name(self.op)));
            let t = crate::stats::ops_enabled().then(std::time::Instant::now);
            if !self.dstore.is_empty() {
                resolve_stores(&e, std::mem::take(&mut self.dstore), &self.scan, self.pos, &mut self.undef);
            }
            self.sync.end(ProtocolObject::from_ref(&*e), Sync::RENDER);
            e.endEncoding();
            self.pass_vis = false;
            // Occlusion work recorded inside the pass: one 1-thread kernel, right after it.
            if let Some(q) = self.qops.take() {
                if let Some(enc) = new_cenc(&q.cb, "qops") {
                    self.sync.internal(ProtocolObject::from_ref(&*enc));
                    enc.setComputePipelineState(&q.pso);
                    unsafe { q.table.setAddress_atIndex(q.gpu, 0) };
                    self.tab0_clobbered = true;
                    enc.setArgumentTable(Some(&q.table));
                    enc.dispatchThreads_threadsPerThreadgroup(MTLSize { width: 1, height: 1, depth: 1 }, MTLSize { width: 1, height: 1, depth: 1 });
                    enc.endEncoding();
                }
            }
            if let Some(t) = t {
                crate::stats::op_time(crate::stats::OP_ENCODER_END, t.elapsed().as_nanos() as u64);
            }
        }
    }

    /// The next zeroed segment slot of the region, if it has one left: (buffer, offset, GPU address).
    fn vis_slot(&mut self) -> Option<(Retained<ProtocolObject<dyn MTLBuffer>>, u64, u64)> {
        let (b, off, gpu, used) = self.vis_region.as_mut()?;
        if *used >= VIS_SLOTS {
            return None;
        }
        let r = (b.clone(), *off + *used * 8, *gpu + *used * 8);
        *used += 1;
        Some(r)
    }

    fn vis_free(&self) -> u64 {
        self.vis_region.as_ref().map_or(0, |r| VIS_SLOTS - r.3)
    }

    /// M4DX_ENC_FOLD: work about to continue the open compute encoder saves an encoder of its own. The first
    /// work in the ExecuteCommandLists barrier's encoder is counted when it ends (end_compute).
    fn folds_into(&self) -> bool {
        self.cenc.is_some() && !(self.ecl_cenc && self.pl_cops == 0)
    }

    fn end_compute(&mut self) {
        self.ecl_stamped = false;
        if std::mem::take(&mut self.ecl_cenc) && self.pl_cops > 0 {
            fold_noted("ecl");
        }
        if let Some(e) = self.cenc.take() {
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
    /// M4DX_UAV_RESOURCE: the UAV accesses behind `uav_access`, by resource (crate::uavres; ANY for
    /// unknown): which stages may have read or written which UAVs since the UAV barriers that ordered
    /// them. `uav_access` is the union of their stages. Empty when the flag is off.
    uav_log: Vec<UavAcc>,
    /// M4DX_UAV_RESOURCE: reads a UAV barrier on a resource left to later writers of it (Sync::uav_barrier_on):
    /// (resource, stages that may have read it). Render work waited for them at the barrier; a dispatch
    /// that may write the resource waits for them (uav_before_dispatch).
    uav_war: Vec<(u64, MTLStages)>,
    /// (after, before) stages of the D3D12 barriers recorded since the pending barrier was last taken
    /// in full. What of them is still pending at the end of the list (`tail`) must order the next
    /// lists: the end of encode_stream_carry issues it (encode_tail_barrier), or a carried render pass
    /// hands it to the next list.
    recorded: Option<(MTLStages, MTLStages)>,
    /// M4DX_DISPATCH_OVERLAP=1: what the dispatches of the open compute encoder access.
    dov: DispatchDeps,
    /// M4DX_RR_NARROW: `draw`'s buffer for a draw's resources, kept so draws don't allocate.
    rr_keys: Vec<u64>,
    /// M4DX_ENC_FENCE: the queue's fence pool (tailed lists only; None = off, see Sync::fenced).
    fpool: Option<Arc<FencePool>>,
    /// The fence the open app render encoder updates when it ends (Sync::end).
    fcur: Option<FenceRef>,
    /// (texture handle, render encoder) for attachments a render pass wrote since the handle's last
    /// transition in this call: a transition out of RENDER_TARGET / DEPTH_WRITE waits for that encoder.
    writers: Vec<(u64, FenceRef)>,
    /// Every list of the call so far kept `writers` (tailed, fenced): a handle not in it had no
    /// attachment write since its last transition in this call (earlier calls: the call's barrier).
    writers_all: bool,
    /// Attachments of the open render encoder (fcur): a transition of one keeps it as their writer.
    fcur_att: Vec<u64>,
    /// (handle, FencePool era) at each resource's last transition in this call: render encoders after
    /// that era are the only ones that can have accessed it in its current state.
    trans: Vec<(u64, u64)>,
    /// The FencePool era when the call began (with writers_all).
    call_era: Option<u64>,
    /// Render encoders whose draws may have accessed UAVs since the last UAV barrier or full barrier;
    /// None when not all of them are known (list start without a tail, too many, no fence).
    uav_encs: Option<Vec<FenceRef>>,
    /// Fence waits of the compute slot of `pending`: (producer encoder, the 'after' stages to wait for
    /// with a queue barrier instead if the fence can't be used). Their stages are not in pending[0].
    fwait: Vec<(FenceRef, MTLStages)>,
    /// M4DX_RENDER_DEPS: which render work has to wait for earlier dispatches (RenderDeps).
    rd: RenderDeps,
}

/// M4DX_RENDER_DEPS (queue.rs Sync::rd_*): instead of making every later render encoder wait for every
/// earlier dispatch, a D3D12 barrier whose 'before' state includes compute work leaves an obligation on
/// the resource it names, if a dispatch not yet ordered before later render work may have accessed it.
/// A render pass or draw that may access such a resource waits for Dispatch (a queue barrier in its
/// encoder); others don't.
#[derive(Clone, PartialEq)]
struct RenderDeps {
    /// Accesses of dispatches not yet ordered before all later render work: (resource or ANY, write,
    /// through a UAV).
    log: Vec<RdAcc>,
    /// Obligations: render work that may access `res` waits for Dispatch first.
    due: Vec<RdDue>,
    /// The base rules would have left a Dispatch wait pending for the next render encoder (diagnostics).
    shadow: bool,
    /// The open render encoder: stages that waited for Dispatch in it (an M4DX_RENDER_DEPS queue barrier).
    enc: MTLStages,
    /// The open render encoder would have waited for Dispatch with the base rules; draws in it that didn't
    /// (diagnostics: passlog `D`).
    enc_shadow: bool,
    freed: u32,
}

impl Default for RenderDeps {
    fn default() -> RenderDeps {
        RenderDeps { log: Vec::new(), due: Vec::new(), shadow: false, enc: MTLStages::empty(), enc_shadow: false, freed: 0 }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct RdAcc {
    res: u64,
    write: bool,
    uav: bool,
}

/// A dispatch wrote (`wrote`) or only read (`read`) `res` before a barrier that orders it for later
/// render work.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct RdDue {
    res: u64,
    wrote: bool,
    read: bool,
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

/// A fence of the queue's FencePool, given to one producer render encoder.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct FenceRef {
    slot: u32,
    era: u64,
}

/// M4DX_ENC_FENCE: a ring of MTLFences for one queue's in-order encoding (queue mode). Each app render
/// encoder of a tailed list gets the next one and updates it when it ends (after its vertex and fragment
/// stages); a compute encoder that consumes its output waits for that fence instead of a queue barrier on
/// every earlier fragment stage (bench/fencebench.m). A slot handed to a newer encoder (`era`) or not
/// updated yet can't be waited for: the waiter falls back to the queue barrier.
pub(crate) struct FencePool {
    device: Arc<Device>,
    inner: Mutex<FencePoolInner>,
}

#[derive(Default)]
struct FencePoolInner {
    fences: Vec<Mtl<ProtocolObject<dyn MTLFence>>>,
    /// Per slot: (era = allocation number of its current encoder, its update was encoded).
    state: Vec<(u64, bool)>,
    next: u64,
}

impl FencePool {
    const SLOTS: usize = 256;

    fn new(device: &Arc<Device>) -> FencePool {
        FencePool { device: device.clone(), inner: Mutex::new(FencePoolInner::default()) }
    }

    /// The next fence, for a new producer encoder.
    fn alloc(&self) -> Option<FenceRef> {
        let mut p = self.inner.lock().unwrap();
        if p.fences.is_empty() {
            let f = (0..FencePool::SLOTS).map(|_| self.device.mtl.newFence().map(Mtl)).collect::<Option<Vec<_>>>()?;
            p.fences = f;
            p.state = vec![(0, false); FencePool::SLOTS];
        }
        p.next += 1;
        let era = p.next;
        let f = FencePool::of_era(era);
        p.state[f.slot as usize] = (era, false);
        Some(f)
    }

    /// The era of the last encoder given a fence (0: none yet).
    fn now(&self) -> u64 {
        self.inner.lock().unwrap().next
    }

    /// The fence of the encoder given era `era`.
    fn of_era(era: u64) -> FenceRef {
        FenceRef { slot: (era % FencePool::SLOTS as u64) as u32, era }
    }

    /// The producer encoder ends: encodes the update and marks the fence as waitable.
    fn update(&self, f: FenceRef, enc: &ProtocolObject<dyn MTL4CommandEncoder>, stages: MTLStages) {
        let mut p = self.inner.lock().unwrap();
        if p.state[f.slot as usize].0 != f.era {
            return;
        }
        enc.updateFence_afterEncoderStages(&p.fences[f.slot as usize], stages);
        p.state[f.slot as usize].1 = true;
    }

    /// The fence still belongs to `f`'s encoder and its update is encoded (earlier on this queue).
    fn waitable(&self, f: FenceRef) -> Option<Retained<ProtocolObject<dyn MTLFence>>> {
        let p = self.inner.lock().unwrap();
        (p.state.get(f.slot as usize) == Some(&(f.era, true))).then(|| p.fences[f.slot as usize].0.clone())
    }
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
    states: Vec<(u64, u32)>,
    uav_log: Vec<UavAcc>,
    uav_war: Vec<(u64, MTLStages)>,
    writers: Vec<(u64, FenceRef)>,
    writers_all: bool,
    trans: Vec<(u64, u64)>,
    call_era: Option<u64>,
    uav_encs: Option<Vec<FenceRef>>,
    fwait: Vec<(FenceRef, MTLStages)>,
    rd: RenderDeps,
}

/// M4DX_UAV_RESOURCE: shader `stages` may have read (or, with `write`, written) UAV resource `res`
/// (crate::uavres::ANY: any UAV).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct UavAcc {
    stages: MTLStages,
    write: bool,
    res: u64,
}

impl SyncTail {
    /// M4DX_ENCODE_EARLY: the pending barrier as one end-of-list barrier (both slots' union), for a next list
    /// encoded at Close that can't adopt it.
    fn barrier(&self) -> Option<(MTLStages, MTLStages)> {
        let u = self.pending.iter().flatten().fold(None, |acc: Option<(MTLStages, MTLStages)>, (a, b)| Some(acc.map_or((*a, *b), |(x, y)| (x | *a, y | *b))));
        u.filter(|(a, b)| !a.is_empty() && !b.is_empty())
    }
}

impl Default for SyncTail {
    fn default() -> SyncTail {
        // The first list of a call: the call's barrier ordered everything earlier, so no UAV access is
        // outstanding (uav_access empty) and every one later is known.
        SyncTail {
            pending: [None, None],
            attachments: Vec::new(),
            geo_wait: MTLStages::empty(),
            geo_res: Vec::new(),
            uav_access: MTLStages::empty(),
            states: Vec::new(),
            writers: Vec::new(),
            writers_all: true,
            trans: Vec::new(),
            call_era: None,
            uav_encs: Some(Vec::new()),
            fwait: Vec::new(),
            uav_log: Vec::new(),
            uav_war: Vec::new(),
            rd: RenderDeps::default(),
        }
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
        // M4DX_UAV_RESOURCE: earlier lists' accesses are unknown, as for uav_access.
        let uav_log = if crate::uavres::uav_resource() { vec![UavAcc { stages: Sync::SHADERS, write: true, res: crate::uavres::ANY }] } else { Vec::new() };
        let start = Sync::slots(start.0, start.1);
        Sync { inpass_rr: false, inpass_last: (MTLStages::empty(), MTLStages::empty()), pending: start, producer: MTLStages::empty(), attachments: Vec::new(), geo_wait, geo_res: Vec::new(), rr: false, geo_drawn: false, geo_recent: MTLStages::empty(), recent_other: false, geo_pass: false, uav_access, tailed: false, app: start, int_before: MTLStages::empty(), states: Vec::new(), uav_log, uav_war: Vec::new(), recorded: None, fpool: None, fcur: None, writers: Vec::new(), writers_all: false, fcur_att: Vec::new(), trans: Vec::new(), call_era: None, uav_encs: None, fwait: Vec::new(), rd: RenderDeps::default(), dov: DispatchDeps::default(), rr_keys: Vec::new() }
    }
}

impl Sync {
    fn full() -> bool {
        barrier_mode() == 3
    }

    /// M4DX_ENC_FENCE applies: a tailed list (queue mode) with M4DX_LIST_CARRY and M4DX_PRODUCER_NARROW,
    /// default barrier modes. Producer render encoders update fences; compute encoders whose pending
    /// barrier comes from known render encoders wait for those fences instead of every earlier stage.
    fn fenced(&self) -> bool {
        self.fpool.is_some() && self.tailed && list_carry() && producer_narrow() && !Sync::full() && barrier_mode() == 0 && !list_sync_full()
    }

    /// The open render encoder (fcur) writes `attachments`: it is their last writer.
    fn note_writes(&mut self, attachments: &[u64]) {
        if !self.fenced() {
            return;
        }
        let Some(f) = self.fcur else {
            // An attachment write without a fence: `writers` no longer knows every writer.
            self.writers_all = false;
            return;
        };
        self.fcur_att = attachments.to_vec();
        for a in attachments.iter().filter(|a| **a != 0) {
            self.writers.retain(|(h, _)| h != a);
            self.writers.push((*a, f));
        }
    }

    /// The fences to wait for, instead of `a`'s render stages, for the compute part of a barrier on
    /// `resource` (0 = UAV barrier) from `before`: the render encoders that made the accesses it orders.
    /// None: not known, the queue barrier stays. Called before the transition updates `writers`.
    fn fence_producers(&self, resource: u64, before: u32, after: u32) -> Option<Vec<FenceRef>> {
        if !self.fenced() {
            return None;
        }
        if before == 0x8 && uav_track() && !uav_full() && (resource == 0 && after == 0x8 || resource != 0 && after & !(0x1 | 0x8 | 0x40 | 0x80) == 0) {
            // A UAV barrier, or UAV -> shader read of one resource: the render encoders that accessed
            // UAVs since the last UAV barrier (uav_access's render stages).
            return self.uav_encs.clone().filter(|v| !v.is_empty());
        }
        if resource != 0 && (before == 0x4 || before == 0x10) {
            // Out of RENDER_TARGET / DEPTH_WRITE: only attachment writes of render passes happen in those
            // states; the last pass writing it waited for the earlier ones (Sync::pass, Fragment->Fragment).
            // No pass of this call wrote it since its last transition: nothing to wait for (writes of
            // earlier calls are ordered by the call's barrier).
            return match self.writers.iter().find(|(h, _)| *h == resource) {
                Some((_, f)) => Some(vec![*f]),
                None => self.writers_all.then(Vec::new),
            };
        }
        if resource != 0 && before != 0 && before & !0xc00 == 0 && !copy_narrow() {
            // Out of COPY_DEST / COPY_SOURCE: only copies access it in those states, and without
            // M4DX_COPY_NARROW every copy is synchronised on both sides (Sync::transfer, a full barrier
            // that every later encoder is ordered after); the render stages in the copy states stand
            // for copies done with render passes, which are M4DX's own (also full barriers).
            return Some(Vec::new());
        }
        if resource != 0 && after != 0 && after & !0xc00 == 0 && !copy_narrow() {
            // Into COPY_DEST / COPY_SOURCE: only copies consume it, and each waits for everything itself.
            return Some(Vec::new());
        }
        if resource != 0 && self.writers_all {
            // Any other state: the render encoders that can have accessed it since its last transition
            // in this call (or since the call began: earlier work is ordered by the call's barrier), if
            // they are few. The open one counts (its era is in the range).
            let since = self.trans.iter().find(|(h, _)| *h == resource).map(|(_, e)| *e).or(self.call_era)?;
            let now = self.fpool.as_ref()?.now();
            if now.saturating_sub(since) as usize <= enc_fence_max() {
                return Some((since + 1..=now).map(FencePool::of_era).collect());
            }
        }
        None
    }

    /// `need_recorded(a, b)`, with the compute part waiting for `fences` instead of `a`'s render stages
    /// when there are any.
    fn need_fenced(&mut self, a: MTLStages, b: MTLStages, fences: &Option<Vec<FenceRef>>) {
        let Some(fences) = fences.as_ref().filter(|_| b.intersects(Sync::COMPUTE) && a.intersects(Sync::RENDER)) else {
            // (Some(empty) fences: no render encoder made the accesses; the compute part waits only for
            // the non-render stages.)
            self.need_recorded(a, b);
            return;
        };
        self.need_recorded(a, b & !Sync::COMPUTE);
        let fa = a & Sync::RENDER;
        let qa = a & !Sync::RENDER;
        Sync::or_into(&mut self.pending, qa, b & Sync::COMPUTE);
        Sync::or_into(&mut self.app, qa, b & Sync::COMPUTE);
        let (ra, rb) = self.recorded.unwrap_or((MTLStages::empty(), MTLStages::empty()));
        self.recorded = Some((ra | a, rb | b));
        for f in fences {
            let n = self.fwait.len();
            match self.fwait.iter_mut().find(|(g, _)| g == f) {
                Some(w) => w.1 |= fa,
                None if n < enc_fence_max() => self.fwait.push((*f, fa)),
                None => {
                    // Too many producers: the queue barrier for the rest.
                    Sync::or_into(&mut self.pending, fa, b & Sync::COMPUTE);
                    Sync::or_into(&mut self.app, fa, b & Sync::COMPUTE);
                }
            }
        }
        crate::passlog::ev(|| format!("f {} {:x} {:x}", fences.len(), fa.0, qa.0));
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
                self.uav_log = t.uav_log;
                self.uav_war = t.uav_war;
            }
            if self.fenced() {
                self.writers = t.writers;
                self.writers_all = t.writers_all;
                self.trans = t.trans;
                // The first list of the call: render encoders from here on are this call's.
                self.call_era = t.call_era.or_else(|| self.fpool.as_ref().filter(|_| t.writers_all).map(|p| p.now()));
                self.uav_encs = if uav_track() { t.uav_encs } else { None };
                self.fwait = t.fwait;
            }
            self.rd = t.rd;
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
        if self.int_before.intersects(Sync::RENDER) {
            // M4DX_RENDER_DEPS: M4DX's own work that no render encoder of this list waited for (its waits
            // end with the list): barriers in the next lists keep render work waiting for it.
            self.rd_unknown();
        }
        // Without M4DX_ENC_FENCE the fence fields stay as in SyncTail::default, so tails compare as
        // before (M4DX_QUEUE_THREADS' predicted chunk start states).
        let fenced = self.fenced();
        SyncTail {
            pending: std::mem::take(&mut self.app),
            attachments: std::mem::take(&mut self.attachments),
            geo_wait: self.geo_wait,
            geo_res: std::mem::take(&mut self.geo_res),
            uav_access: self.uav_access,
            states: std::mem::take(&mut self.states),
            uav_log: std::mem::take(&mut self.uav_log),
            uav_war: std::mem::take(&mut self.uav_war),
            writers: std::mem::take(&mut self.writers),
            writers_all: self.writers_all || !fenced,
            trans: std::mem::take(&mut self.trans),
            call_era: self.call_era,
            uav_encs: if fenced { self.uav_encs.take() } else { Some(Vec::new()) },
            fwait: std::mem::take(&mut self.fwait),
            rd: RenderDeps { log: std::mem::take(&mut self.rd.log), due: std::mem::take(&mut self.rd.due), shadow: self.rd.shadow, ..Default::default() },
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
        if crate::uavres::uav_resource() {
            crate::passlog::ev(|| format!("x {k}"));
        }
        self.pending[k] = None;
        if k == 0 {
            self.fwait.clear();
        }
        if !self.split() {
            if let Some(p) = &mut self.pending[1 - k] {
                p.0 = after;
            }
        }
        self.app[k] = None;
        self.int_before &= !Sync::KINDS[k];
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
        if crate::uavres::uav_resource() {
            crate::passlog::ev(|| format!("n {:x} {:x} i", after.0, before.0));
        }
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

    /// Everything after waits for everything before (M4DX's own passes).
    fn pending_all(&mut self) {
        self.pending = Sync::slots(MTLStages::All, MTLStages::All);
        self.fwait.clear();
        self.app = [None, None];
        self.int_before = Sync::COMPUTE | Sync::RENDER;
        self.recorded = None;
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
    fn copy(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>, cont: bool) {
        crate::passlog::ev(|| "Y".to_string());
        self.rd_unknown();
        if cont {
            if barrier_mode() != 2 {
                // M4DX_DISPATCH_OVERLAP: a deferred barrier may still order earlier dispatches.
                let compute_pending = self.pending[0].is_some() || self.dov.pre;
                let after = if compute_pending { MTLStages::Dispatch | MTLStages::Blit } else { MTLStages::Blit };
                crate::stats::barrier_kind("enc_copy", after.bits() as u64, MTLStages::Blit.bits() as u64);
                enc.barrierAfterEncoderStages_beforeEncoderStages_visibilityOptions(after, MTLStages::Blit, MTL4VisibilityOptions::Device);
            }
        } else {
            crate::stats::count(crate::stats::ENCODERS, 1);
            note_encoder(enc);
        }
        self.need(MTLStages::Blit, MTLStages::Blit);
        self.emit(enc, Sync::COMPUTE);
        self.need_int(MTLStages::Blit, Sync::COMPUTE | Sync::RENDER);
        if dispatch_overlap() {
            self.dov.unknown();
        }
    }

    /// A UAV barrier (no resource, both states UNORDERED_ACCESS), unless M4DX_UAV_FULL=1.
    fn uav_barrier(resource: u64, before: u32, after: u32) -> bool {
        resource == 0 && before == 0x8 && after == 0x8 && !uav_full()
    }

    fn need(&mut self, after: MTLStages, before: MTLStages) {
        if crate::uavres::uav_resource() {
            crate::passlog::ev(|| format!("n {:x} {:x}", after.0, before.0));
        }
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
        let (a, b) = self.recorded?;
        let (_, pb) = self.union()?;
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
        let fences = self.fence_producers(resource, before, after);
        if resource != 0 && self.fenced() {
            // A transition: later attachment writes start a new history (the open pass still writes its
            // attachments after it).
            self.writers.retain(|(h, _)| *h != resource);
            if let Some(f) = self.fcur.filter(|_| self.fcur_att.contains(&resource)) {
                self.writers.push((resource, f));
            }
            // Render encoders after this one may access it in the new state; the open one too.
            if let Some(p) = self.fpool.as_ref() {
                let era = p.now() - self.fcur.map_or(0, |_| 1);
                self.trans.retain(|(h, _)| *h != resource);
                self.trans.push((resource, era));
            }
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
        // A UAV barrier (texture 0, both states UNORDERED_ACCESS) orders UAV accesses, which only shaders
        // make: shader stages on both sides. M4DX_UAV_FULL=1: a full barrier, as before.
        let (mut a, b) = if resource == 0 && before == 0x8 && after == 0x8 && !uav_full() {
            (state_stages(0x8), state_stages(0x8))
        } else if resource == 0 {
            (MTLStages::All, MTLStages::All)
        } else {
            (state_stages(before), state_stages(after))
        };
        if self.uav_tracked() && before == 0x8 {
            // M4DX_UAV_TRACK: UAV accesses before the barrier were made by the stages in uav_access;
            // earlier ones are ordered by the last UAV barrier, which made every later shader stage wait.
            if resource == 0 && after == 0x8 && !uav_full() {
                a = self.uav_access;
                // M4DX_UAV_RESOURCE: reads that earlier UAV barriers on one resource left to its later
                // writers are ordered by this one too.
                for (_, st) in self.uav_war.drain(..) {
                    a |= st;
                }
                self.uav_log.clear();
                // Its 'before' is every shader stage: all later accesses are ordered after these.
                self.uav_access = MTLStages::empty();
                if self.fenced() {
                    self.uav_encs = Some(Vec::new());
                }
                crate::passlog::ev(|| format!("u {:x}", a.0));
                if a.is_empty() {
                    return;
                }
            } else if resource != 0 && after & !(0x1 | 0x8 | 0x40 | 0x80) == 0 {
                // A transition to shader-read (or UAV) states: only shaders consume it, and the last UAV
                // barrier made them all wait for the accesses it covered. Not reset (one resource).
                // M4DX_UAV_RESOURCE: only writes of this resource matter to later reads.
                a &= if self.uav_res_on() { self.uav_stages(resource, true) } else { self.uav_access };
                crate::passlog::ev(|| format!("u {:x}", a.0));
                if a.is_empty() {
                    return;
                }
            }
        }
        // M4DX_RENDER_DEPS: render work waits for the dispatches this barrier covers only where it may
        // access the resource (Sync::rd_oblige, rd_draw); the compute part stays as it is.
        if a.contains(MTLStages::Dispatch) && b.intersects(Sync::RENDER) && self.rd_on() && self.rd_oblige(resource, before, after) {
            let (bc, br) = (b & !Sync::RENDER, b & Sync::RENDER);
            if !bc.is_empty() {
                self.barrier_tail(resource, before, after, a, bc, &fences);
            }
            let ar = a & !MTLStages::Dispatch;
            if !ar.is_empty() {
                self.barrier_tail(resource, before, after, ar, br, &None);
            }
            return;
        }
        self.barrier_tail(resource, before, after, a, b, &fences);
    }

    /// The pending barrier (and deferred geometry waits) for a D3D12 barrier waiting for `a` stages and
    /// making `b` stages wait.
    fn barrier_tail(&mut self, resource: u64, before: u32, after: u32, a: MTLStages, b: MTLStages, fences: &Option<Vec<FenceRef>>) {
        if !narrow_stages() || after == 0 || b == MTLStages::All || Sync::full() || barrier_mode() == 2 {
            self.need_fenced(a, b, fences);
            return;
        }
        // Narrow: vertex-side stages reach SRV (NON_PIXEL_SHADER_RESOURCE) and UAV states only
        // through shader accesses, which `draw` waits for where a pipeline makes them. Other states
        // that include them (vertex/constant/index buffers, indirect arguments, stream output) keep
        // the wait on the whole pass.
        let geometry = MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh;
        let other = after & !0x48;
        let strict = if other == 0 { MTLStages::empty() } else { state_stages(other) };
        let defer = b & geometry & !strict;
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
        }
        self.need_fenced(a, b & !defer, fences);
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
        self.uav_log.clear();
        self.uav_war.clear();
        if self.fenced() {
            self.uav_encs = Some(Vec::new());
            self.writers.clear();
        }
    }

    /// M4DX_UAV_RESOURCE (with M4DX_UAV_TRACK and the default barrier mode).
    pub(crate) fn uav_res_on(&self) -> bool {
        crate::uavres::uav_resource() && self.uav_tracked()
    }

    /// Stages that may have written (`write`) or read or written resource `r` since the UAV barriers
    /// that ordered them (`uav_log`).
    fn uav_stages(&self, r: u64, write: bool) -> MTLStages {
        self.uav_log.iter().filter(|e| (e.write || !write) && (e.res == crate::uavres::ANY || e.res == r)).fold(MTLStages::empty(), |a, e| a | e.stages)
    }

    /// M4DX_UAV_RESOURCE: `stages` may have accessed the UAVs `keys` (ANY: any UAV).
    fn uav_note(&mut self, stages: MTLStages, write: bool, keys: &[u64]) {
        if !self.uav_res_on() || keys.is_empty() {
            return;
        }
        // Many distinct resources: fold into one entry for any UAV (conservative).
        let any = keys.contains(&crate::uavres::ANY) || self.uav_log.len() + keys.len() > 512;
        let keys: &[u64] = if any { &[crate::uavres::ANY] } else { keys };
        crate::passlog::ev(|| format!("a {:x} {} {}", stages.0, write as u8, keys.iter().map(|k| format!("{k:x}")).collect::<Vec<_>>().join(" ")));
        for &res in keys {
            let e = UavAcc { stages, write, res };
            // An entry for any UAV with these stages (and at least this access) already covers it.
            if self.uav_log.iter().any(|o| o.stages.contains(stages) && (o.write || !write) && (o.res == res || o.res == crate::uavres::ANY)) {
                continue;
            }
            self.uav_log.push(e);
        }
        self.uav_access |= stages;
    }

    /// M4DX_UAV_RESOURCE: a UAV barrier on resource `r`. Shaders after it wait for the stages that may
    /// have written `r`; render work also for the stages that may only have read it (a later write
    /// would need that; render writers aren't checked), dispatches only once one may write `r`
    /// (uav_before_dispatch, `uav_war`). Accesses of other UAVs stay unordered.
    fn uav_barrier_on(&mut self, r: u64) {
        let w = self.uav_stages(r, true);
        let rd = self.uav_stages(r, false) & !w;
        // Its accesses of `r` are ordered now (reads by `uav_war`); accesses of any UAV stay.
        self.uav_log.retain(|e| e.res != r);
        self.uav_access = self.uav_log.iter().fold(MTLStages::empty(), |a, e| a | e.stages);
        if !rd.is_empty() {
            match self.uav_war.iter_mut().find(|(k, _)| *k == r) {
                Some(e) => e.1 |= rd,
                None => self.uav_war.push((r, rd)),
            }
        }
        let rend = w | rd;
        crate::passlog::ev(|| format!("u {:x} r {:x} {:x}", rend.0, w.0, r));
        let b = state_stages(0x8);
        // M4DX_ENC_FENCE: the render encoders that accessed UAVs since the last UAV barrier (a superset).
        let fences = self.fence_producers(0, 0x8, 0x8);
        if !w.is_empty() {
            self.barrier_tail(0, 0x8, 0x8, w, b & Sync::COMPUTE, &fences);
        }
        let mut rend = rend;
        if rend.contains(MTLStages::Dispatch) && self.rd_on() && self.rd_oblige(r, 0x8, 0x8) {
            // M4DX_RENDER_DEPS: only render work that may access `r` waits for the dispatches.
            rend &= !MTLStages::Dispatch;
        }
        if !rend.is_empty() {
            self.barrier_tail(0, 0x8, 0x8, rend, b & !Sync::COMPUTE, &None);
        }
    }

    /// M4DX_UAV_RESOURCE: a dispatch that may access UAVs `keys` (writing them with `write`) follows: it
    /// waits for the reads UAV barriers left to later writers of them.
    fn uav_before_dispatch(&mut self, write: bool, keys: &[u64]) {
        if !write || self.uav_war.is_empty() || !self.uav_res_on() {
            return;
        }
        let any = keys.contains(&crate::uavres::ANY);
        let mut a = MTLStages::empty();
        self.uav_war.retain(|(k, st)| {
            let hit = any || keys.contains(k);
            if hit {
                a |= *st;
            }
            !hit
        });
        if !a.is_empty() {
            crate::passlog::ev(|| format!("w {:x}", a.0));
            self.need_recorded(a, MTLStages::Dispatch);
        }
    }

    /// M4DX_UAV_RESOURCE, at the end of a list whose state doesn't go on to the next one in full
    /// (M4DX_LIST_CARRY's SyncTail): reads left to later writers become a wait for dispatches now,
    /// which the list's tail carries on.
    fn uav_flush_war(&mut self) {
        let a = self.uav_war.drain(..).fold(MTLStages::empty(), |a, (_, st)| a | st);
        if !a.is_empty() {
            crate::passlog::ev(|| format!("w {:x}", a.0));
            self.need_recorded(a, MTLStages::Dispatch);
        }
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
        if (geo || any) && self.fenced() {
            match (self.fcur, self.uav_encs.as_mut()) {
                (Some(f), Some(v)) if v.contains(&f) => {}
                (Some(f), Some(v)) if v.len() < enc_fence_max() => v.push(f),
                _ => self.uav_encs = None,
            }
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
    fn emit(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>, stages: MTLStages) {
        if Sync::full() {
            barrier("emit_full", enc, MTLStages::All, MTLStages::All);
            self.pending = [None, None];
            self.app = [None, None];
            self.int_before = MTLStages::empty();
            self.recorded = None;
            return;
        }
        let k = Sync::kind(stages);
        if let Some((mut after, before)) = self.view(k) {
            let now = before & stages;
            // M4DX_ENC_FENCE: the compute slot's fence waits; the queue barrier covers those that can't.
            let mut waits = Vec::new();
            if k == 0 && !self.fwait.is_empty() {
                let pool = self.fpool.clone().unwrap();
                for (f, fa) in std::mem::take(&mut self.fwait) {
                    match pool.waitable(f) {
                        Some(fence) => waits.push(fence),
                        None => after |= fa,
                    }
                }
            }
            if !now.is_empty() && !(after.is_empty() && (!waits.is_empty() || self.fenced())) {
                crate::passlog::ev(|| format!("Q {:x} {:x}", after.0, now.0));
                barrier("emit", enc, after, now);
            }
            if !now.is_empty() && !waits.is_empty() {
                crate::passlog::ev(|| format!("F {} {:x}", waits.len(), now.0));
                crate::stats::barrier_kind("fence_wait", waits.len() as u64, now.bits() as u64);
                for w in &waits {
                    enc.waitForFence_beforeEncoderStages(w, now);
                }
            }
            if now.intersects(MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh) {
                self.geo_drawn = false;
            }
            self.producer |= self.producer_for(before, stages);
            if k == 1 {
                self.rd_taken(after, before);
            }
            // The rest (the other kind's stages) stays pending for the next encoder of that kind.
            self.taken(k, after);
        }
    }

    /// The open app encoder (running `stages`) ends: the producer barrier, if it waited for one.
    fn end(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>, stages: MTLStages) {
        if stages == Sync::RENDER {
            if let (Some(f), Some(pool)) = (self.fcur.take(), self.fpool.as_ref()) {
                // M4DX_ENC_FENCE: consumers of this pass's output may wait for this instead of a queue barrier.
                crate::passlog::ev(|| format!("g {}", f.slot));
                self.fcur_att.clear();
                pool.update(f, enc, MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh | MTLStages::Fragment);
            }
        }
        if stages == Sync::RENDER && std::mem::take(&mut self.rd.enc_shadow) {
            crate::passlog::ev(|| format!("D {} {}", self.rd.freed, !self.rd.enc.is_empty() as u8));
        }
        let mut before = std::mem::replace(&mut self.producer, MTLStages::empty());
        let geometry = MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh;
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
        }
        if std::mem::take(&mut self.geo_pass) && !before.contains(geometry) && !Sync::full() && barrier_mode() != 2 {
            // Narrow: this encoder's vertex-side stages took the deferred geometry wait (`draw`); later
            // vertex-side work waits for them only, not for this encoder's fragment work.
            let vis = if barrier_mode() == 1 { MTL4VisibilityOptions::None } else { MTL4VisibilityOptions::Device };
            crate::stats::count(crate::stats::BARRIERS, 1);
            crate::stats::barrier_kind("end_geo", geometry.bits() as u64, geometry.bits() as u64);
            crate::passlog::ev(|| format!("p {:x}", geometry.0));
            enc.barrierAfterStages_beforeQueueStages_visibilityOptions(geometry, geometry, vis);
        }
        if before.is_empty() || Sync::full() || barrier_mode() == 2 {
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
        let Some((after, before)) = self.view(1) else {
            self.rd_shadow_in();
            return true;
        };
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
        self.rd_shadow_in();
        self.rd_taken(after, before);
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

    /// The pending barrier for render work, (after, render part of before), when it orders render stages
    /// after render stages (what in_pass's `split` ends the pass for).
    fn in_pass_render(&self) -> Option<(MTLStages, MTLStages)> {
        self.view(1).filter(|(after, before)| after.intersects(Sync::RENDER) && before.intersects(Sync::RENDER)).map(|(a, b)| (a, b & Sync::RENDER))
    }

    /// The list's pending barrier, applied to the render pass it continues (Interp::adopt_carry, when
    /// no draw of the pass wrote UAVs): queue barriers for its draws; compute stages stay pending.
    fn carry_in(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>) {
        self.geo_recent = MTLStages::empty();
        self.recent_other = false;
        if let Some((after, before)) = self.view(1) {
            let render = before & Sync::RENDER;
            if !render.is_empty() {
                crate::passlog::ev(|| format!("q {:x} {:x}", after.0, render.0));
                barrier("carry", enc, after, render);
            }
            if render.intersects(MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh) {
                self.geo_drawn = false;
            }
            self.producer |= self.producer_for(before, Sync::RENDER);
            self.rd_taken(after, before);
            // Compute stages stay pending.
            self.taken(1, after);
        }
        self.rd_shadow_in();
    }

    /// M4DX_RENDER_DEPS is on for this list: queue mode with a tail, M4DX_LIST_CARRY and the per-kind
    /// pending barriers of M4DX_PRODUCER_NARROW (Sync::split), and M4DX_UAV_RESOURCE's bindings.
    fn rd_on(&self) -> bool {
        crate::uavres::render_deps() && self.split() && list_carry() && self.uav_res_on()
    }

    /// Render stages that M4DX_RENDER_DEPS waits for or makes wait.
    const RD_STAGES: MTLStages = MTLStages::Vertex.union(MTLStages::Object).union(MTLStages::Mesh).union(MTLStages::Fragment);

    /// A render encoder took a pending barrier (`after`, `before`). If it waits for Dispatch with every
    /// render stage, its producer barrier orders all later render work after every earlier dispatch:
    /// no obligation is left.
    fn rd_taken(&mut self, after: MTLStages, before: MTLStages) {
        if after.contains(MTLStages::Dispatch) && before.contains(Sync::RD_STAGES) && !(self.rd.log.is_empty() && self.rd.due.is_empty()) {
            crate::passlog::ev(|| format!("o retire {} {}", self.rd.log.len(), self.rd.due.len()));
            self.rd.log.clear();
            self.rd.due.clear();
        }
        if after.contains(MTLStages::Dispatch) {
            self.rd.shadow = false;
            // The draws after this barrier in the encoder wait for every earlier dispatch already.
            self.rd.enc |= before & Sync::RD_STAGES;
        }
    }

    /// Diagnostics: the base rules would have made the open render encoder wait for Dispatch here.
    fn rd_shadow_in(&mut self) {
        if std::mem::take(&mut self.rd.shadow) {
            self.rd.enc_shadow = true;
        }
    }

    /// M4DX_RENDER_DEPS: a dispatch follows that may access the UAVs `uav` (writing them with `write`)
    /// and read `reads` (SRVs, CBVs, indirect arguments).
    fn rd_dispatch(&mut self, uav: &[u64], write: bool, reads: &[u64]) {
        if !self.rd_on() {
            return;
        }
        let log = &mut self.rd.log;
        let mut add = |res: u64, write: bool, uav: bool| {
            if !log.iter().any(|e| e.res == res && (e.write || !write) && (e.uav || !uav)) {
                log.push(RdAcc { res, write, uav });
            }
        };
        for &k in uav {
            add(k, write, true);
        }
        for &k in reads {
            add(k, false, false);
        }
        if self.rd.log.len() > 1024 {
            // Many distinct resources: any (every barrier after leaves obligations on its resource).
            crate::passlog::ev(|| "o fold".to_string());
            self.rd.log = vec![RdAcc { res: crate::uavres::ANY, write: true, uav: true }];
        }
    }

    /// M4DX_RENDER_DEPS: a barrier (`resource` 0: a UAV barrier on every UAV) orders accesses of earlier
    /// dispatches before later render work. Leaves obligations on the resources dispatches may have
    /// accessed (none if none did; any resource after a dispatch with unknown UAVs) and returns true, or
    /// false when render work must wait for Dispatch as before (aliasing barriers, too many obligations).
    fn rd_oblige(&mut self, resource: u64, before: u32, after: u32) -> bool {
        let mut due: Vec<RdDue> = Vec::new();
        let mut push = |res: u64, write: bool| match due.iter_mut().find(|d| d.res == res) {
            Some(d) => {
                d.wrote |= write;
                d.read |= !write;
            }
            None => due.push(RdDue { res, wrote: write, read: !write }),
        };
        if resource != 0 {
            for e in self.rd.log.iter().filter(|e| e.res == resource || e.res == crate::uavres::ANY) {
                push(resource, e.write);
            }
        } else if Sync::uav_barrier(resource, before, after) {
            // (A dispatch with unknown UAVs: an obligation on any resource, which the next render work
            // that touches any resource takes.)
            for e in self.rd.log.iter().filter(|e| e.uav) {
                push(e.res, e.write);
            }
        } else {
            crate::passlog::ev(|| "o* global".to_string());
            return false;
        }
        crate::passlog::ev(|| format!("o {:x} {}", resource, due.iter().map(|d| format!("{:x}:{}{}", d.res, if d.wrote { "w" } else { "" }, if d.read { "r" } else { "" })).collect::<Vec<_>>().join(" ")));
        for d in due {
            match self.rd.due.iter_mut().find(|e| e.res == d.res) {
                Some(e) => {
                    e.wrote |= d.wrote;
                    e.read |= d.read;
                }
                None => self.rd.due.push(d),
            }
        }
        if self.rd.due.len() > 256 {
            // Too many: render work waits for Dispatch as before (the obligations stay until then).
            crate::passlog::ev(|| "o* many".to_string());
            return false;
        }
        self.rd.shadow = true;
        true
    }

    /// M4DX_RENDER_DEPS: compute-side work whose accesses aren't tracked (narrowed copies; M4DX's own
    /// passes, copies, UAV clears and resolves left at a list's end: Sync::take_tail) may have accessed
    /// anything: until render work waits for it, a barrier on any resource leaves an obligation on that
    /// resource, and a UAV barrier on every UAV keeps the wait. (Within a list their own All->All wait,
    /// pending until a render encoder takes it, orders them: Sync::pending_all.)
    fn rd_unknown(&mut self) {
        if self.rd_on() && !self.rd.log.iter().any(|e| e.res == crate::uavres::ANY && e.write && e.uav) {
            self.rd.log.push(RdAcc { res: crate::uavres::ANY, write: true, uav: true });
        }
    }

    /// M4DX_RENDER_DEPS has obligations for the open render encoder to check.
    fn rd_pending(&self) -> bool {
        !self.rd.due.is_empty() && self.rd.enc != Sync::RD_STAGES
    }

    /// The stages a draw (or pass) has to wait for Dispatch with: those of the groups whose resources
    /// `(reads, writes, stages)` meet an obligation (ANY: any resource).
    fn rd_hazard(&self, groups: &[(&[u64], &[u64], MTLStages)]) -> MTLStages {
        let any = crate::uavres::ANY;
        let hit = |keys: &[u64], f: &dyn Fn(&RdDue) -> bool| keys.iter().any(|&k| self.rd.due.iter().any(|d| f(d) && (k == any || d.res == any || k == d.res)));
        let mut st = MTLStages::empty();
        for &(reads, writes, stages) in groups {
            if hit(reads, &|d| d.wrote) || hit(writes, &|d| d.wrote || d.read) {
                st |= stages;
                crate::passlog::ev(|| {
                    let m = |keys: &[u64], f: &dyn Fn(&RdDue) -> bool| {
                        keys.iter().filter(|&&k| self.rd.due.iter().any(|d| f(d) && (k == any || d.res == any || k == d.res))).map(|k| format!("{k:x}")).collect::<Vec<_>>().join(",")
                    };
                    format!("Dh {:x} r:{} w:{}", stages.0, m(reads, &|d| d.wrote), m(writes, &|d| d.wrote || d.read))
                });
            }
        }
        st
    }

    /// M4DX_RENDER_DEPS: the next draw of the open render encoder (or the pass itself) waits for Dispatch
    /// with `stages`. The encoder's producer barrier then orders all later render work after it, as the
    /// base rules do for the encoder that takes a barrier, which leaves no obligation. (Keeping the
    /// obligations instead, for later render work that touches them, made 101 of HZD's 143 render
    /// encoders per frame wait for Dispatch, vs 17: each such wait also waits for later dispatches.)
    /// It waits with every render stage even when only the pixel stage touches the resource: the
    /// obligations go, and later draws of the encoder may touch them from vertex-side stages.
    fn rd_wait(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>, stages: MTLStages) {
        let st = (stages | Sync::RD_STAGES) & !self.rd.enc;
        if st.is_empty() {
            return;
        }
        crate::passlog::ev(|| format!("q {:x} {:x} d", MTLStages::Dispatch.0, st.0));
        barrier("render_deps", enc, MTLStages::Dispatch, st);
        self.producer |= Sync::RD_STAGES;
        self.rd.enc = Sync::RD_STAGES;
        self.rd.log.clear();
        self.rd.due.clear();
    }

    /// M4DX_RENDER_DEPS: a draw in the open render encoder that may access `groups` (Sync::rd_hazard).
    fn rd_draw(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>, groups: &[(&[u64], &[u64], MTLStages)]) {
        let st = if self.rd_pending() { self.rd_hazard(groups) } else { MTLStages::empty() };
        if !st.is_empty() {
            self.rd_wait(enc, st);
        }
        if self.rd.enc_shadow && self.rd.enc.is_empty() {
            self.rd.freed += 1;
        }
    }

    /// A new encoder of application work: dispatches. `access`: what the dispatch may access
    /// (M4DX_DISPATCH_OVERLAP; None: unknown).
    fn app(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>, access: Option<&DispatchAccess>) {
        crate::stats::count(crate::stats::ENCODERS, 1);
        note_encoder(enc);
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
    fn transfer_continue(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>) {
        if dispatch_overlap() {
            self.dov.unknown();
        }
        if barrier_mode() != 2 {
            let vis = if barrier_mode() == 1 { MTL4VisibilityOptions::None } else { MTL4VisibilityOptions::Device };
            let stages = MTLStages::Dispatch | MTLStages::Blit;
            enc.barrierAfterEncoderStages_beforeEncoderStages_visibilityOptions(stages, stages, vis);
        }
        barrier("transfer_cont", enc, MTLStages::All, MTLStages::All);
        self.attachments.clear();
        self.geo_clear();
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
        self.rd.enc = MTLStages::empty();
        self.rd.enc_shadow = false;
        self.rd.freed = 0;
        self.emit(enc, Sync::RENDER);
        if self.rd_on() {
            self.rd_shadow_in();
            // M4DX_RENDER_DEPS: attachment loads and stores (fragment stage) write them.
            if self.rd_pending() {
                let att: Vec<u64> = attachments.iter().copied().filter(|a| *a != 0).collect();
                let st = self.rd_hazard(&[(&[], &att, MTLStages::Fragment)]);
                if !st.is_empty() {
                    self.rd_wait(enc, st);
                }
            }
        }
        self.geo_recent = MTLStages::empty();
        self.recent_other = false;
        for a in attachments {
            if *a != 0 && !self.attachments.contains(a) {
                self.attachments.push(*a);
            }
        }
        if self.fenced() {
            self.fcur = self.fpool.as_ref().and_then(|p| p.alloc());
            self.note_writes(attachments);
        }
    }

    /// M4DX's own work: waits for everything before it; everything after it waits for it.
    fn internal(&mut self, enc: &ProtocolObject<dyn MTL4CommandEncoder>) {
        crate::passlog::ev(|| "I".to_string());
        if dispatch_overlap() {
            self.dov.unknown();
        }
        full_barrier(enc);
        self.attachments.clear();
        self.geo_clear();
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
    *V.get_or_init(|| std::env::var("M4DX_INPASS_SPLIT").is_ok_and(|v| v.trim() == "1"))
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

/// M4DX_ENC_FENCE=1 (queue mode, with M4DX_LIST_CARRY=1 and M4DX_PRODUCER_NARROW=1): a compute encoder
/// that waits for render work a barrier names (a transition out of RENDER_TARGET / DEPTH_WRITE of a
/// texture a known pass wrote; a UAV barrier or UAV -> SRV transition after known UAV-accessing passes,
/// with M4DX_UAV_TRACK=1) waits for fences those render encoders update instead of a queue barrier on
/// every earlier vertex/fragment stage (Sync::need_fenced, FencePool). Off by default.
fn enc_fence() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_ENC_FENCE").is_ok_and(|v| v == "1"))
}

/// M4DX_ENC_FENCE_MAX (default 8): fence waits per compute encoder (and UAV-accessing render encoders
/// tracked between UAV barriers); more fall back to the queue barrier.
fn enc_fence_max() -> usize {
    static V: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_ENC_FENCE_MAX").ok().and_then(|v| v.parse().ok()).unwrap_or(8))
}

/// M4DX_UAV_FULL=1: UAV barriers are full barriers (the old behaviour).
fn uav_full() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_UAV_FULL").is_ok_and(|v| v == "1"))
}

/// A UAV barrier naming its resource (wire v33: the resource with both states UNORDERED_ACCESS) becomes
/// one without (texture 0), as older captures and the PE side before v31 sent it; returns the resource
/// (0 for anything else). D3D12 transitions always change the state, so these can't be transitions.
pub(crate) fn uav_barrier_resource(c: &mut wire::m4dx_cmd_barrier) -> u64 {
    if c.texture != 0 && c.state_before == 0x8 && c.state_after == 0x8 {
        std::mem::replace(&mut c.texture, 0)
    } else {
        0
    }
}

/// M4DX_UAV_RESOURCE: the UAVs a compute pipeline may access with the bound root arguments.
fn uav_keys(u: &crate::uavres::UavUse, root: &RootState) -> Vec<u64> {
    let mut k = Vec::new();
    let (hash, data) = root.sig.as_ref().map_or((0, &[][..]), |s| (s.ir.1, &root.data[..]));
    crate::uavres::resolve(u, hash, data, &mut k);
    k
}

/// M4DX_RENDER_DEPS: the resources a draw with pipeline `p` may (read, write) with the bound state, for its
/// vertex-side stages and its pixel stage (attachments count as pixel-stage writes). ANY for unknown.
#[allow(clippy::type_complexity)]
fn rd_draw_keys(it: &Interp, p: &Pipeline) -> ((Vec<u64>, Vec<u64>), (Vec<u64>, Vec<u64>)) {
    let (hash, data) = it.root[0].sig.as_ref().map_or((0, &[][..]), |s| (s.ir.1, &it.root[0].data[..]));
    let (mut gr, mut gw, mut pr, mut pw) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    crate::uavres::resolve(&p.rd_geo, hash, data, &mut gr);
    crate::uavres::resolve(&p.uav_geo, hash, data, if p.uav_geo.writes { &mut gw } else { &mut gr });
    for vb in &it.vbs {
        gr.extend(crate::uavres::buffer_key(vb.gpu_va));
    }
    for va in it.draw_extra {
        gr.extend(crate::uavres::buffer_key(va));
    }
    if p.so.is_some() {
        gw.push(crate::uavres::ANY);
    }
    crate::uavres::resolve(&p.rd_ps, hash, data, &mut pr);
    crate::uavres::resolve(&p.uav_ps, hash, data, if p.uav_ps.writes { &mut pw } else { &mut pr });
    pw.extend(attachments(it.rts.as_ref()).into_iter().filter(|a| *a != 0));
    ((gr, gw), (pr, pw))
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

/// M4DX_LIST_SYNC=1: every command list waits for all earlier work (no per-call barrier).
/// `M4DX_ECL_IDLE=0`: the ExecuteCommandLists barrier even when the queue is idle (the old path).
/// `M4DX_WAIT_GATE=1` (default off; needs M4DX_ENCODE_ASYNC=queue, the default): ID3D12CommandQueue::Wait goes to
/// the queue's thread like Signal and ExecuteCommandLists, which holds it (and everything queued after it) on the CPU
/// until the fence has the value or a queue has encoded a GPU signal of it, and only then encodes the GPU wait. A
/// Metal 4 queue wait that hasn't resolved after ~4 s is dropped without an error (research/gpu_wait_contention.md),
/// so GPU waits for values only the CPU (or a later Signal) will provide can't be left on the GPU. The app's thread
/// no longer drains the queue at a Wait. Read once.
pub(crate) fn wait_gate() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_WAIT_GATE").is_ok_and(|v| !v.is_empty() && v != "0"))
}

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

/// M4DX_WAIT_GATE: blocks the queue's thread until `ev` (the fence's event when the app called Wait, as the GPU wait
/// without the gate would use) reaches `value`, or a GPU signal of at least `value` is encoded against it while it is
/// still the fence's event. After a CPU rewind the old event goes to u64::MAX once its pending GPU signals land
/// (`Fence::cpu_signal`), which ends the wait as it ends a GPU wait on it.
fn gate_wait(f: &crate::device::Fence, ev: &ProtocolObject<dyn MTLSharedEvent>, value: u64) {
    let t = std::time::Instant::now();
    let mut watched = false;
    let mut warned = false;
    loop {
        let seq = crate::device::gate_seq();
        if ev.signaledValue() >= value || f.gpu_promised(ev, value) {
            if watched {
                crate::stats::add_time(crate::stats::WAIT_GATED, t.elapsed().as_nanos() as u64);
            }
            return;
        }
        if !watched {
            crate::device::gate_watch(ev, value);
            watched = true;
        }
        if !warned && t.elapsed() > std::time::Duration::from_secs(3) {
            warned = true;
            eprintln!("m4dx: queue Wait for fence value {value} held on the CPU for over 3 s (the fence is at {})", ev.signaledValue());
        }
        crate::device::gate_wait_change(seq, std::time::Duration::from_millis(100));
    }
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

    #[test]
    fn chunk_cut_rules() {
        use wire::*;
        // A list whose last command other than state, discards and barriers is a draw may leave its pass open.
        assert!(may_leave_pass(&list(&[M4DX_OP_DISPATCH, M4DX_OP_DRAW, M4DX_OP_BARRIER, M4DX_OP_SET_PIPELINE, M4DX_OP_DISCARD])));
        assert!(!may_leave_pass(&list(&[M4DX_OP_DRAW, M4DX_OP_DISPATCH, M4DX_OP_BARRIER])));
        assert!(!may_leave_pass(&list(&[M4DX_OP_DRAW_INDEXED, M4DX_OP_WRITE_QUERY])));
        assert!(!may_leave_pass(&list(&[M4DX_OP_SET_PIPELINE])));
        // A list may continue a pass if a draw comes before anything but state and barriers.
        assert!(may_adopt_carry(&list(&[M4DX_OP_BARRIER, M4DX_OP_SET_PIPELINE, M4DX_OP_DRAW_INDEXED])));
        assert!(!may_adopt_carry(&list(&[M4DX_OP_BARRIER, M4DX_OP_CLEAR_RTV, M4DX_OP_DRAW])));
    }

    #[test]
    fn early_carry_candidates() {
        use wire::*;
        let rts = |tex: u64| {
            let mut r: m4dx_cmd_set_render_targets = unsafe { std::mem::zeroed() };
            r.h = m4dx_cmd_header { op: M4DX_OP_SET_RENDER_TARGETS as _, flags: 0, size: size_of::<m4dx_cmd_set_render_targets>() as _ };
            r.count = 1;
            r.rt[0].texture = tex;
            unsafe { std::slice::from_raw_parts(&r as *const _ as *const u8, size_of::<m4dx_cmd_set_render_targets>()) }.to_vec()
        };
        let a = [rts(1), list(&[M4DX_OP_DRAW])].concat();
        let same = [list(&[M4DX_OP_BARRIER]), rts(1), list(&[M4DX_OP_DRAW_INDEXED])].concat();
        let other = [rts(2), list(&[M4DX_OP_DRAW])].concat();
        assert!(carry_candidate(&a, &same));
        assert!(!carry_candidate(&a, &other));
        // No render targets set before the first draw: nothing to adopt.
        assert!(!carry_candidate(&a, &list(&[M4DX_OP_DRAW])));
        // The first list ends with a dispatch: no pass left open.
        assert!(!carry_candidate(&[a.clone(), list(&[M4DX_OP_DISPATCH])].concat(), &same));
    }
}
