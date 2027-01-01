// SPDX-License-Identifier: LGPL-3.0-or-later
//! M4DX unix side, loaded by Wine's ntdll as `m4dxbridge.so` next to `m4dxbridge.dll`.
//!
//! Wine finds the entry points through the exported `__wine_unix_call_funcs` table:
//! the PE side calls entry N with a pointer to the parameter struct for call N.
#![allow(non_camel_case_types, non_upper_case_globals, non_snake_case, dead_code)]

use core::ffi::c_void;
use std::sync::Arc;

use objc2_metal::*;

pub mod cache_id;
pub mod calls;
pub mod capture;
pub mod capture_pack;
pub mod clear;
pub mod device;
pub mod discard;
pub mod dxbc_scan;
pub mod dxc;
pub mod dxil_scan;
pub mod dxilconv;
pub mod encode_pool;
pub mod formats;
pub mod gpufreq;
mod evcount;
mod gate;
pub mod gpuevent;
pub mod gs_passthru;
pub mod gsemu;
pub mod handles;
pub mod hdr;
pub mod idle;
pub mod macview;
pub mod msc;
pub mod msc_dump;
pub mod occlusion;
pub mod pacing;
pub mod passlog;
pub mod pipeline;
pub mod pso_cache;
pub mod pso_defer;
pub mod pso_prio;
pub mod queue;
#[cfg(test)]
mod queue_fuzz;
pub mod resolve;
pub mod rtc;
pub mod shader_cache;
pub mod sig;
pub mod so;
pub mod sogs;
pub mod stereo;
pub mod upscale;
pub mod stereo_compare;
pub mod stereo_cut;
pub mod stereo_near;
pub mod stereo_reproject;
pub mod stereo_sbs;
pub mod stats;
pub mod swapchain;
pub mod texinit;
pub mod faultlog;
pub mod timestamps;
pub mod tune;
pub mod uavres;

/// Debug switches read once: `env::var_os` takes a lock and copies (~95 ns under Rosetta), too
/// much for per-draw checks.
/// Whether the switch `name` is on: set, and neither empty nor "0".
pub(crate) fn env_on(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty() && v != "0")
}

pub mod env_flags {
    use std::sync::OnceLock;
    fn flag(cell: &'static OnceLock<bool>, name: &str) -> bool {
        *cell.get_or_init(|| crate::env_on(name))
    }
    pub fn trace() -> bool {
        static F: OnceLock<bool> = OnceLock::new();
        flag(&F, "M4DX_TRACE")
    }
    pub fn verify_copies() -> bool {
        static F: OnceLock<bool> = OnceLock::new();
        flag(&F, "M4DX_VERIFY_COPIES")
    }
    pub fn sync() -> bool {
        static F: OnceLock<bool> = OnceLock::new();
        flag(&F, "M4DX_SYNC")
    }
}

pub mod wire {
    include!(concat!(env!("OUT_DIR"), "/unixcalls.rs"));
}

use handles::Object;

pub type NTSTATUS = u32;
const STATUS_SUCCESS: NTSTATUS = 0;
const STATUS_UNSUCCESSFUL: NTSTATUS = 0xC000_0001;
const STATUS_INVALID_HANDLE: NTSTATUS = 0xC000_0008;
const STATUS_INVALID_PARAMETER: NTSTATUS = 0xC000_000D;
const STATUS_NO_MEMORY: NTSTATUS = 0xC000_0017;
const STATUS_NOT_SUPPORTED: NTSTATUS = 0xC000_00BB;
const STATUS_TIMEOUT: NTSTATUS = 0x0000_0102;

pub type UnixEntry = unsafe extern "C" fn(*mut c_void) -> NTSTATUS;

fn log(msg: &str) {
    eprintln!("m4dx: {msg}");
}

/// Casts the params pointer and runs `f`; null params are rejected.
/// Every unix call runs in its own autorelease pool. The calling threads are the app's (Wine) threads, which never
/// drain one: whatever Metal and Core Animation autorelease there (a synchronous Present's drawable and its objects)
/// was otherwise kept until the thread exits. With HZD, which presents from ~14 long-lived job threads, that broke
/// every MTL4CommandQueue waitForEvent in the system (other processes included) until HZD exited; a pool per call,
/// or presenting from the queue thread (which has one per op), avoids it (research/gpu_wait_contention.md).
/// M4DX_CALL_POOL=0: no pool (the old behaviour).
fn with<T>(args: *mut c_void, f: impl FnOnce(&mut T) -> NTSTATUS) -> NTSTATUS {
    match unsafe { (args as *mut T).as_mut() } {
        Some(p) if call_pool() => objc2::rc::autoreleasepool(|_| f(p)),
        Some(p) => f(p),
        None => STATUS_INVALID_PARAMETER,
    }
}

fn call_pool() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_CALL_POOL").map_or(true, |v| v.trim() != "0"))
}

fn copy_name(dst: &mut [core::ffi::c_char], name: &str) {
    dst.fill(0);
    let n = dst.len() - 1;
    for (d, s) in dst.iter_mut().zip(name.bytes().take(n)) {
        *d = s as _;
    }
}

/// This build's id (tools/build-id.sh via build.rs), checked against the PE side's in `probe`.
pub const BUILD_ID: &str = env!("M4DX_BUILD_ID");

fn c_str(src: &[core::ffi::c_char]) -> String {
    let bytes: Vec<u8> = src.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Path of this unix library (dladdr on one of its own functions).
fn unix_path() -> String {
    #[repr(C)]
    struct DlInfo {
        fname: *const core::ffi::c_char,
        fbase: *mut c_void,
        sname: *const core::ffi::c_char,
        saddr: *mut c_void,
    }
    unsafe extern "C" {
        fn dladdr(addr: *const c_void, info: *mut DlInfo) -> i32;
    }
    let mut info = DlInfo { fname: core::ptr::null(), fbase: core::ptr::null_mut(), sname: core::ptr::null(), saddr: core::ptr::null_mut() };
    if unsafe { dladdr(unix_path as *const c_void, &mut info) } == 0 || info.fname.is_null() {
        return "?".into();
    }
    unsafe { core::ffi::CStr::from_ptr(info.fname) }.to_string_lossy().into_owned()
}

/// The build id handshake: logs `pe <id> unix <id>` once per distinct PE id and decides whether a
/// mismatch may run (M4DX_ALLOW_MIXED_BUILDS=1). Returns true when the PE side may go on.
fn check_build(pe_id: &str, pe_path: &str, unix_path: &str) -> (bool, bool) {
    use std::sync::Mutex;
    static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let mixed = pe_id != BUILD_ID;
    let allow = std::env::var("M4DX_ALLOW_MIXED_BUILDS").is_ok_and(|v| v == "1");
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !seen.iter().any(|s| s == pe_id) {
        seen.push(pe_id.to_string());
        log(&format!("pe {pe_id} unix {BUILD_ID}"));
        if mixed && allow {
            log(&format!("MIXED BUILDS (allowed by M4DX_ALLOW_MIXED_BUILDS=1): PE {pe_id} ({pe_path}) vs unix {BUILD_ID} ({unix_path})"));
        } else if mixed {
            log(&format!(
                "refusing to initialise: mixed builds: PE side {pe_id} ({pe_path}) but unix side {BUILD_ID} ({unix_path}). \
                 The unix library comes from WINEDLLPATH (the tree tools/run-in-bottle.sh runs from), the PE DLLs from \
                 the tree that installed them: run from the tree you installed, or set M4DX_ALLOW_MIXED_BUILDS=1"
            ));
        }
    }
    (mixed, !mixed || allow)
}

unsafe extern "C" fn probe(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_probe_params| {
        p.unix_wire_version = wire::M4DX_WIRE_VERSION;
        p.unix_arch = if cfg!(target_arch = "x86_64") { 1 } else if cfg!(target_arch = "aarch64") { 2 } else { 0 };
        // Another wire version: the struct past device_name may not exist; report ours and stop.
        let wire_ok = p.wire_version == wire::M4DX_WIRE_VERSION;
        if wire_ok {
            let upath = unix_path();
            copy_name(&mut p.unix_build_id, BUILD_ID);
            copy_name(&mut p.unix_path, &upath);
            let (mixed, go_on) = check_build(&c_str(&p.pe_build_id), &c_str(&p.pe_path), &upath);
            p.mixed = mixed as u32;
            if !go_on {
                return wire::M4DX_STATUS_MIXED_BUILDS as NTSTATUS;
            }
        }
        let Some(dev) = MTLCreateSystemDefaultDevice() else { return STATUS_NOT_SUPPORTED };
        p.metal4 = dev.supportsFamily(MTLGPUFamily::Metal4) as u32;
        copy_name(&mut p.device_name, &dev.name().to_string());
        if !wire_ok { STATUS_NOT_SUPPORTED } else { STATUS_SUCCESS }
    })
}

unsafe extern "C" fn device_create(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_device_create_params| {
        let Some(d) = device::Device::create() else { return STATUS_NOT_SUPPORTED };
        p.metal4 = d.mtl.supportsFamily(MTLGPUFamily::Metal4) as u32;
        p.dedicated_video_memory = d.mtl.recommendedMaxWorkingSetSize();
        p.timestamp_frequency = d.mtl.queryTimestampFrequency();
        if crate::dxilconv::typed_bounds() {
            p.flags |= wire::M4DX_DEVICE_TYPED_BOUNDS;
        }
        if crate::dxilconv::rewrite_flags() & crate::dxilconv::rw::CUSTOM_BORDER != 0 {
            p.flags |= wire::M4DX_DEVICE_CUSTOM_BORDER;
        }
        if crate::dxilconv::rewrite_flags() & crate::dxilconv::rw::ARRAY_TWINS != 0 {
            p.flags |= wire::M4DX_DEVICE_ARRAY_TWINS;
        }
        if crate::dxilconv::typed_pad() {
            p.flags |= wire::M4DX_DEVICE_TYPED_PAD;
        }
        copy_name(&mut p.name, &d.mtl.name().to_string());
        p.device = handles::into_handle(Object::Device(Arc::new(d)));
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn gpu_timestamp(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_gpu_timestamp_params| {
        let Some(dev) = (unsafe { handles::device(p.device) }) else { return STATUS_INVALID_HANDLE };
        let (mut cpu, mut gpu) = (0u64, 0u64);
        unsafe { dev.mtl.sampleTimestamps_gpuTimestamp(std::ptr::NonNull::from(&mut cpu), std::ptr::NonNull::from(&mut gpu)) };
        // sampleTimestamps reports nanoseconds; counter-heap timestamps tick at queryTimestampFrequency.
        p.gpu = (gpu as u128 * dev.mtl.queryTimestampFrequency() as u128 / 1_000_000_000) as u64;
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn object_release(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_object_release_params| {
        unsafe { handles::release(p.handle) };
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn queue_create(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_queue_create_params| {
        let Some(dev) = (unsafe { handles::device(p.device) }) else { return STATUS_INVALID_HANDLE };
        let Some(q) = queue::Queue::create(&dev) else { return STATUS_NO_MEMORY };
        p.queue = handles::into_handle(Object::Queue(Arc::new(q)));
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn texture_create(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_texture_create_params| {
        let Some(dev) = (unsafe { handles::device(p.device) }) else { return STATUS_INVALID_HANDLE };
        let shape = device::TexShape {
            dimension: if p.dimension == 0 { 3 } else { p.dimension },
            width: p.width,
            height: p.height,
            depth_or_array: p.array_size,
            mips: p.mip_levels,
            samples: p.sample_count,
            dxgi_format: p.dxgi_format,
            flags: p.flags,
        };
        let heap = if p.heap != 0 {
            let Some(h) = (unsafe { handles::heap(p.heap) }) else { return STATUS_INVALID_HANDLE };
            Some(h)
        } else {
            None
        };
        let Some(t) = device::Texture::create_shaped(&dev, &shape, heap.as_ref().map(|h| (h, p.heap_offset))) else {
            return STATUS_NOT_SUPPORTED;
        };
        p.resource_id = t.mtl.gpuResourceID().to_raw();
        let t = Arc::new(t);
        let rtc_layers = t.rtc.is_some().then(|| t.mtl.arrayLength() as u32);
        if crate::env_on("M4DX_DUMP_TEXTURES") {
            device::LIVE_TEXTURES.lock().unwrap().push(Arc::downgrade(&t));
        }
        texinit::created(&t, p.flags);
        let usage = crate::passlog::on().then(|| t.mtl.usage().0);
        p.texture = handles::into_handle(Object::Texture(t));
        // M4DX_PASSLOG `Tc <texture> <DXGI format> <M4DX_TEXTURE_* flags> <MTLTextureUsage> <placed|committed>` (pass_cost.py).
        if let Some(u) = usage {
            crate::passlog::write(&[format!("Tc {:x} {} {:x} {:x} {}", p.texture, p.dxgi_format, p.flags, u, if p.heap != 0 { "placed" } else { "committed" })]);
        }
        uavres::add_id(p.resource_id, p.texture);
        // M4DX_RT_COMPRESS: the whole-texture ID is what descriptors of whole-texture views hold.
        if let Some(layers) = rtc_layers {
            rtc::note_view(p.resource_id, p.texture, 0, u32::MAX, 0, layers);
        }
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn swapchain_create(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_swapchain_create_params| {
        let Some(q) = (unsafe { handles::queue(p.queue) }) else { return STATUS_INVALID_HANDLE };
        if p.buffer_count == 0 || p.buffer_count as usize > p.back_buffers.len() {
            return STATUS_INVALID_PARAMETER;
        }
        match swapchain::Swapchain::create(&q, p.hwnd, p.width, p.height, p.dxgi_format, p.buffer_count) {
            Ok(sc) => {
                for (i, bb) in sc.back_buffers.lock().unwrap().iter().enumerate() {
                    p.back_buffers[i] = handles::into_handle(Object::Texture(bb.clone()));
                }
                p.swapchain = handles::into_handle(Object::Swapchain(Arc::new(sc)));
                STATUS_SUCCESS
            }
            Err(e) => {
                log(&format!("swapchain_create: {e}"));
                STATUS_UNSUCCESSFUL
            }
        }
    })
}

/// Wire v32: the PE side's stereo output geometry is on (research/stereo.md, src/dxgi/stereo_win.cpp).
unsafe extern "C" fn stereo_output(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_stereo_output_params| {
        stereo::set_output(p);
        STATUS_SUCCESS
    })
}

/// Wire v33 (M4DX_HDR=1, research/hdr.md): the EDR capabilities of the screen showing a DXGI output.
unsafe extern "C" fn output_hdr(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_output_hdr_params| {
        let i = hdr::screen_info([p.x as f64, p.y as f64, p.w as f64, p.h as f64]);
        p.flags = i.flags;
        p.max_potential_edr = i.max_potential_edr;
        p.max_reference_edr = i.max_reference_edr;
        p.max_edr = i.max_edr;
        p.primaries = i.primaries;
        p.screen_index = i.index;
        STATUS_SUCCESS
    })
}

/// Wire v33 (M4DX_HDR=1): SetColorSpace1 / SetHDRMetaData on the swapchain's layer, or its state (test hook).
unsafe extern "C" fn swapchain_colorspace(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_swapchain_colorspace_params| {
        let Some(sc) = (unsafe { handles::swapchain(p.swapchain) }) else { return STATUS_INVALID_HANDLE };
        match sc.colorspace(p) {
            Ok(()) => STATUS_SUCCESS,
            Err(e) => {
                log(&format!("swapchain colour space: {e}"));
                STATUS_INVALID_PARAMETER
            }
        }
    })
}

unsafe extern "C" fn swapchain_present(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_swapchain_present_params| {
        let Some(sc) = (unsafe { handles::swapchain(p.swapchain) }) else { return STATUS_INVALID_HANDLE };
        rtc::present();
        match stats::timed(stats::PRESENT, || sc.present(p.index, p.sync_interval)) {
            Ok(()) => STATUS_SUCCESS,
            Err(e) => {
                log(&format!("present: {e}"));
                STATUS_UNSUCCESSFUL
            }
        }
    })
}

unsafe extern "C" fn queue_submit(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_queue_submit_params| {
        let Some(q) = (unsafe { handles::queue(p.queue) }) else { return STATUS_INVALID_HANDLE };
        q.idle.note_submitter();
        // M4DX_RT_COMPRESS: the profile, if it changed (at most once a second).
        rtc::flush(false);
        let lists: &[wire::m4dx_cmd_list] = if p.count == 0 || p.lists == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(p.lists as *const wire::m4dx_cmd_list, p.count as usize) }
        };
        match stats::timed(stats::SUBMIT, || q.submit(lists)) {
            Ok(()) => STATUS_SUCCESS,
            Err(e) => {
                log(&format!("submit: {e}"));
                STATUS_UNSUCCESSFUL
            }
        }
    })
}

unsafe extern "C" fn fence_create(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_fence_create_params| {
        let Some(dev) = (unsafe { handles::device(p.device) }) else { return STATUS_INVALID_HANDLE };
        let Some(f) = device::Fence::create(&dev, p.initial_value) else { return STATUS_NO_MEMORY };
        p.fence = handles::into_handle(Object::Fence(Arc::new(f)));
        STATUS_SUCCESS
    })
}

/// queue == 0 means a CPU-side ID3D12Fence::Signal.
unsafe extern "C" fn queue_signal(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_queue_fence_params| {
        let Some(f) = (unsafe { handles::fence(p.fence) }) else { return STATUS_INVALID_HANDLE };
        if p.queue == 0 {
            f.cpu_signal(p.value);
            return STATUS_SUCCESS;
        }
        let Some(q) = (unsafe { handles::queue(p.queue) }) else { return STATUS_INVALID_HANDLE };
        q.idle.note_submitter();
        stats::count(stats::QUEUE_SIGNAL, 1);
        passlog::line(|| format!("G {:x} {:x} {}", p.queue, p.fence, p.value));
        // M4DX_ENCODE_ASYNC=queue: after the queue's queued submissions, on its thread.
        // A value below the fence's current one is a rewind, decided now as without the thread; it runs
        // here once the queue's earlier operations have.
        if encode_pool::deferred_submit() && !capture::on() && p.value >= f.value() {
            // M4DX_GPU_EVENT: promised on the fence's GPU event now, so a Wait on another queue can wait there.
            let qa = Arc::as_ptr(&q) as usize;
            let op = move || {
                let promised = if gpuevent::on() { f.gpu_promise(p.value, qa) } else { None };
                f.queued(p.value);
                queue::DeferredOp::Signal(f, p.value, promised)
            };
            if gate::on() {
                q.enqueue_with(op);
            } else {
                q.enqueue(op());
            }
            return STATUS_SUCCESS;
        }
        let mut st = q.lock(); // keep ordering with submissions
        q.signal_locked(&mut st, &f, p.value);
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn queue_wait(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_queue_fence_params| {
        let Some(f) = (unsafe { handles::fence(p.fence) }) else { return STATUS_INVALID_HANDLE };
        // queue == 0: the app released its last reference to the fence; every waiter goes once the GPU signals
        // already issued on it have landed (Fence::release_waiters).
        if p.queue == 0 {
            passlog::line(|| format!("W- 0 {:x} release", p.fence));
            f.release_waiters();
            return STATUS_SUCCESS;
        }
        let Some(q) = (unsafe { handles::queue(p.queue) }) else { return STATUS_INVALID_HANDLE };
        passlog::line(|| format!("W {:x} {:x} {}", p.queue, p.fence, p.value));
        // M4DX_ENCODE_ASYNC=queue: not queued. The queue's thread first runs what was queued before
        // (q.lock drains it), then the wait is scheduled here, on the caller's thread. Queued waits
        // deadlocked vkd3d's test_fence_ping_pong_deadlock_stress (two queues ping-ponging one fence
        // through 4096 waits and signals; Metal's submission threads ended up both blocked in the
        // kernel). Waits are rare (HZD: about 1 per frame).
        // M4DX_WAIT_SKIP_REACHED=1: a value the fence has already reached needs no GPU wait (event values only
        // go up; a rewind swaps the event and is decided at its Signal call, before this one), so the
        // caller doesn't wait for the queue's thread to drain either. HZD calls ~6 Waits per frame on the
        // app's submitting thread, most of them on values already reached.
        if wait_skip_reached() && f.value() >= p.value {
            stats::count(stats::WAIT_SKIPPED, 1);
            passlog::line(|| format!("W- {:x} {:x} {}", p.queue, p.fence, p.value));
            return STATUS_SUCCESS;
        }
        // M4DX_WAIT_GATE: queued like Signal; the queue's thread holds it until the GPU can get past it (gate.rs).
        let can_gate = encode_pool::deferred_submit() && !capture::on();
        stats::timed(stats::QUEUE_WAIT, || {
            let mut ev = device::Mtl(f.event());
            if !(can_gate && gate::active()) {
                let mut st = q.lock(); // everything called before on this queue is encoded
                ev = device::Mtl(f.event());
                if !(can_gate && gate::arm(&f, &ev, p.value)) {
                    q.wait_gpu(&mut st, &f, &ev, p.value);
                    return;
                }
            }
            let qa = Arc::as_ptr(&q) as usize;
            q.enqueue_with(|| {
                gate::queued(qa, &f, &ev, p.value);
                queue::DeferredOp::Wait(f, ev, p.value)
            })
        });
        STATUS_SUCCESS
    })
}

/// `M4DX_WAIT_SKIP_REACHED=1` (default off): ID3D12CommandQueue::Wait returns at once when the fence already
/// has the value, without draining the queue's submit thread or encoding a GPU wait. Read once.
fn wait_skip_reached() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_WAIT_SKIP_REACHED").is_ok_and(|v| !v.is_empty() && v != "0"))
}

unsafe extern "C" fn fence_get(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_fence_get_params| {
        let Some(f) = (unsafe { handles::fence(p.fence) }) else { return STATUS_INVALID_HANDLE };
        let (value, epoch, passed) = f.look(p.value == wire::M4DX_FENCE_GET_REACHED as u64);
        p.value = value;
        // M4DX_TS_MODE=cpu: READBACK values of command buffers done before this value, written first; once
        // per (epoch, value) seen: a later read of the same pair finds those jobs already run.
        let k = epoch + 1;
        use std::sync::atomic::Ordering::{Acquire, Release};
        if f.drained.0.load(Acquire) != k || f.drained.1.load(Acquire) != p.value || passed != 0 {
            timestamps::drain();
            f.drained.1.store(p.value, Release);
            f.drained.0.store(k, Release);
        }
        p.value = value.max(passed);
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn fence_wait(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_fence_wait_params| {
        let Some(f) = (unsafe { handles::fence(p.fence) }) else { return STATUS_INVALID_HANDLE };
        let ms = if p.timeout_ms == u32::MAX { u64::MAX } else { p.timeout_ms as u64 };
        p.reached = stats::timed(stats::FENCE_WAIT, || f.cpu_wait(p.value, ms)) as u32;
        timestamps::drain();
        if p.reached != 0 { STATUS_SUCCESS } else { STATUS_TIMEOUT }
    })
}

// Wire v29: the PE side's one fence-event thread (no thread per SetEventOnCompletion).
unsafe extern "C" fn fence_notify(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_fence_notify_params| {
        let Some(f) = (unsafe { handles::fence(p.fence) }) else { return STATUS_INVALID_HANDLE };
        f.notify(p.value);
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn fence_notify_wait(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_fence_notify_wait_params| {
        let (seq, woke) = device::wait_waiter_wake(p.seq, p.timeout_ms);
        p.seq = seq;
        if woke { STATUS_SUCCESS } else { STATUS_TIMEOUT }
    })
}

unsafe extern "C" fn debug_read_pixel(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_debug_read_pixel_params| {
        let Some(t) = (unsafe { handles::texture(p.texture) }) else { return STATUS_INVALID_HANDLE };
        match t.device.debug_read_pixel(&t, p.x, p.y) {
            Some(rgba) => {
                p.rgba = rgba;
                STATUS_SUCCESS
            }
            None => STATUS_UNSUCCESSFUL,
        }
    })
}

unsafe extern "C" fn host_memory_in_use(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_host_memory_params| {
        let dev = if p.device != 0 { unsafe { handles::device(p.device) } } else { None };
        p.in_use = device::host_memory_in_use(dev.as_deref(), p.ptr) as u64;
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn buffer_create(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_buffer_create_params| {
        let Some(dev) = (unsafe { handles::device(p.device) }) else { return STATUS_INVALID_HANDLE };
        let b = if p.placed_heap != 0 {
            let Some(h) = (unsafe { handles::heap(p.placed_heap) }) else { return STATUS_INVALID_HANDLE };
            device::Buffer::create_placed(&h, p.size, p.heap_offset)
        } else {
            device::Buffer::create_committed(&dev, p.size, p.heap)
        };
        let Some(b) = b else { return STATUS_NO_MEMORY };
        p.gpu_va = b.gpu_va;
        p.cpu_ptr = b.cpu_ptr;
        let size = b.mtl.length() as u64;
        p.buffer = handles::into_handle(Object::Buffer(Arc::new(b)));
        uavres::add_buffer(p.buffer, p.gpu_va, size, p.cpu_ptr);
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn rootsig_create(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_rootsig_create_params| {
        match pipeline::RootSig::create(p) {
            Ok(r) => {
                p.rootsig = handles::into_handle(Object::RootSig(Arc::new(r)));
                STATUS_SUCCESS
            }
            Err(e) => {
                log(&format!("root signature: {e}"));
                STATUS_INVALID_PARAMETER
            }
        }
    })
}

unsafe extern "C" fn pipeline_create_graphics(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_pipeline_create_graphics_params| {
        let Some(dev) = (unsafe { handles::device(p.device) }) else { return STATUS_INVALID_HANDLE };
        let rs = if p.rootsig != 0 { unsafe { handles::rootsig(p.rootsig) } } else { None };
        let sbs_rs = stereo_sbs::enabled().then(|| rs.clone());
        let _prio = pso_prio::raise();
        match stats::timed(stats::PSO_GRAPHICS, || pipeline::Pipeline::create(&dev, p, rs)) {
            Ok(pl) => {
                p.pipeline = handles::into_handle(Object::Pipeline(Arc::new(pl)));
                // M4DX_STEREO=sbs: what the right eye's variant is made from.
                if let Some(rs) = sbs_rs {
                    stereo_sbs::note_pipeline(p.pipeline, &dev, p, rs);
                }
                STATUS_SUCCESS
            }
            Err(e) => {
                log(&format!("graphics pipeline: {e} [{}]", pipeline::stage_names(p)));
                copy_name(&mut p.error, &e);
                STATUS_INVALID_PARAMETER
            }
        }
    })
}

unsafe extern "C" fn sampler_create(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_sampler_create_params| {
        let Some(dev) = (unsafe { handles::device(p.device) }) else { return STATUS_INVALID_HANDLE };
        let Some(s) = device::Sampler::create(&dev, p) else { return STATUS_NOT_SUPPORTED };
        p.resource_id = s.mtl.gpuResourceID().to_raw();
        p.sampler = handles::into_handle(Object::Sampler(Arc::new(s)));
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn view_create(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_view_create_params| {
        let Some(t) = (unsafe { handles::texture(p.texture) }) else { return STATUS_INVALID_HANDLE };
        // M4DX_RT_COMPRESS: a UAV of a compressed texture is a view of its ShaderWrite twin.
        let twin = if p.uav != 0 { t.rtc.as_ref().and_then(|r| r.twin(&t.device)) } else { None };
        let src = twin.unwrap_or(&t.mtl);
        let fmt = if p.dxgi_format == 0 { t.dxgi_format } else { p.dxgi_format };
        let swizzle = if p.uav != 0 { p.swizzle } else { formats::srv_mapping(fmt, p.swizzle, t.mtl.usage().contains(objc2_metal::MTLTextureUsage::RenderTarget)) };
        let whole = p.first_mip == 0
            && (p.mip_count == 0 || p.mip_count == t.mips)
            && p.first_slice == 0
            && (p.slice_count == 0 || p.slice_count == t.array)
            && (p.dxgi_format == 0 || formats::view_format(t.mtl.pixelFormat(), p.dxgi_format) == Some(t.mtl.pixelFormat()))
            && (p.view_type == 0 || device::view_mtl_type(p.view_type) == Some(t.ty))
            && device::view_swizzle(p.dxgi_format, swizzle).is_none();
        let layers = t.mtl.arrayLength() as u32 * if matches!(t.ty, objc2_metal::MTLTextureType::TypeCube | objc2_metal::MTLTextureType::TypeCubeArray) { 6 } else { 1 };
        if whole {
            p.view = 0;
            p.resource_id = src.gpuResourceID().to_raw();
            uavres::add_id(p.resource_id, p.texture);
            if t.rtc.is_some() {
                rtc::note_view(p.resource_id, p.texture, 0, t.mips, 0, layers);
            }
            return STATUS_SUCCESS;
        }
        let Some(v) = device::View::create_on(&t, src, fmt, p.first_mip, p.mip_count, p.first_slice, p.slice_count, p.view_type, swizzle) else {
            return STATUS_NOT_SUPPORTED;
        };
        p.resource_id = v.mtl.gpuResourceID().to_raw();
        if t.rtc.is_some() {
            let first = p.first_slice.min(layers.max(1) - 1);
            let n = if p.slice_count == 0 { layers - first } else { p.slice_count };
            let m = if p.mip_count == 0 { t.mips.saturating_sub(p.first_mip) } else { p.mip_count };
            rtc::note_view(p.resource_id, p.texture, p.first_mip, m, first, n);
        }
        p.view = handles::into_handle(Object::View(Arc::new(v)));
        uavres::add_id(p.resource_id, p.texture);
        if stereo_sbs::enabled() {
            stereo_sbs::note_view(&t, p.resource_id, fmt, p.first_mip, p.mip_count, p.first_slice, p.slice_count, p.view_type, swizzle);
        }
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn pipeline_create_compute(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_pipeline_create_compute_params| {
        let Some(dev) = (unsafe { handles::device(p.device) }) else { return STATUS_INVALID_HANDLE };
        let rs = if p.rootsig != 0 { unsafe { handles::rootsig(p.rootsig) } } else { None };
        let _prio = pso_prio::raise();
        match stats::timed(stats::PSO_COMPUTE, || pipeline::ComputePipeline::create(&dev, p, rs)) {
            Ok(pl) => {
                p.pipeline = handles::into_handle(Object::ComputePipeline(Arc::new(pl)));
                STATUS_SUCCESS
            }
            Err(e) => {
                log(&format!("compute pipeline: {e}"));
                copy_name(&mut p.error, &e);
                STATUS_INVALID_PARAMETER
            }
        }
    })
}

unsafe extern "C" fn heap_create(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_heap_create_params| {
        let Some(dev) = (unsafe { handles::device(p.device) }) else { return STATUS_INVALID_HANDLE };
        let h = if p.host_ptr != 0 { device::Heap::create_host(&dev, p.host_ptr, p.size, p.heap) } else { device::Heap::create(&dev, p.size, p.heap) };
        let Some(h) = h else { return STATUS_NO_MEMORY };
        p.out_heap = handles::into_handle(Object::Heap(Arc::new(h)));
        STATUS_SUCCESS
    })
}

/// Size and alignment for placing a resource: the alignment is at least D3D12's 64 KiB (4 MiB for
/// MSAA) placement granularity, which apps often assume without asking; the size is rounded to
/// 64 KiB only (the PE side rounds the total to the alignment it reports).
unsafe extern "C" fn allocation_info(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_allocation_info_params| {
        let Some(dev) = (unsafe { handles::device(p.device) }) else { return STATUS_INVALID_HANDLE };
        let opts = device::storage_options(p.heap) | objc2_metal::MTLResourceOptions::HazardTrackingModeUntracked;
        let sa = if p.dimension == 1 {
            dev.mtl.heapBufferSizeAndAlignWithLength_options(p.width.max(1) as usize, opts)
        } else {
            let shape = device::TexShape {
                dimension: p.dimension,
                width: p.width as u32,
                height: p.height,
                depth_or_array: p.depth_or_array,
                mips: p.mip_levels,
                samples: p.sample_count,
                dxgi_format: p.dxgi_format,
                flags: p.flags,
            };
            // M4DX_RT_COMPRESS: the larger of the compressed and ShaderWrite layouts.
            if let Some((size, align)) = rtc::allocation_size_align(&dev.mtl, &shape) {
                objc2_metal::MTLSizeAndAlign { size, align }
            } else {
                let Some((desc, ..)) = shape.descriptor() else { return STATUS_NOT_SUPPORTED };
                desc.setStorageMode(objc2_metal::MTLStorageMode::Private);
                dev.mtl.heapTextureSizeAndAlignWithDescriptor(&desc)
            }
        };
        let gran: u64 = if p.sample_count > 1 { 4 << 20 } else { 64 << 10 };
        let align = (sa.align as u64).max(gran);
        p.alignment = align;
        p.size = (sa.size as u64).next_multiple_of(64 << 10);
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn buffer_view_create(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_buffer_view_create_params| {
        let Some(b) = (unsafe { handles::buffer(p.buffer) }) else { return STATUS_INVALID_HANDLE };
        let Some((v, pad)) = device::BufferView::create(&b, p.offset, p.elements, p.dxgi_format, p.writable != 0) else {
            return STATUS_NOT_SUPPORTED;
        };
        p.pad_elements = pad;
        p.resource_id = v.mtl.gpuResourceID().to_raw();
        p.view = handles::into_handle(Object::BufferView(Arc::new(v)));
        uavres::add_id(p.resource_id, p.buffer);
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn swapchain_resize(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_swapchain_resize_params| {
        let Some(sc) = (unsafe { handles::swapchain(p.swapchain) }) else { return STATUS_INVALID_HANDLE };
        if p.buffer_count == 0 || p.buffer_count as usize > p.back_buffers.len() {
            return STATUS_INVALID_PARAMETER;
        }
        // D3D12 apps drain their queues before ResizeBuffers; wait anyway, the old buffers die now.
        {
            let st = sc.queue.lock();
            sc.queue.wait_idle(&st);
        }
        sc.wait_present_idle();
        match sc.resize(p.width, p.height, p.dxgi_format, p.buffer_count) {
            Ok(bufs) => {
                for (i, bb) in bufs.iter().enumerate() {
                    p.back_buffers[i] = handles::into_handle(Object::Texture(bb.clone()));
                }
                STATUS_SUCCESS
            }
            Err(e) => {
                log(&format!("swapchain_resize: {e}"));
                STATUS_UNSUCCESSFUL
            }
        }
    })
}

/// Wine's unix call table: REAL behind the frame-capture check (one branch per call when M4DX_CAPTURE is unset).
#[unsafe(no_mangle)]
pub static __wine_unix_call_funcs: [UnixEntry; wire::M4DX_CALL_COUNT as usize] = [
    entry::<0>, entry::<1>, entry::<2>, entry::<3>, entry::<4>, entry::<5>, entry::<6>, entry::<7>, entry::<8>, entry::<9>,
    entry::<10>, entry::<11>, entry::<12>, entry::<13>, entry::<14>, entry::<15>, entry::<16>, entry::<17>, entry::<18>,
    entry::<19>, entry::<20>, entry::<21>, entry::<22>, entry::<23>, entry::<24>, entry::<25>, entry::<26>, entry::<27>,
    entry::<28>, entry::<29>, entry::<30>, entry::<31>, entry::<32>, entry::<33>, entry::<34>, entry::<35>, entry::<36>,
];

unsafe extern "C" fn entry<const ID: usize>(args: *mut c_void) -> NTSTATUS {
    if capture::on() {
        return capture::call(ID as u32, args, REAL[ID]);
    }
    // M4DX_IDLE_PROBE: what each app thread is doing, for the GPU-idle attribution. Its states name calls
    // 0..32 only; later calls (STEREO_OUTPUT, once per process; OUTPUT_HDR and SWAPCHAIN_COLORSPACE, M4DX_HDR=1
    // only; HOST_MEMORY_IN_USE, write-watch buffers) are not probed (ID is a constant here).
    let _probe = (ID < 32 && idle::on()).then(|| idle::call(ID as u32));
    unsafe { REAL[ID](args) }
}

/// The unix calls themselves. Order must match `enum m4dx_unix_call` in unixcalls.h. The frame replayer
/// (tools/replay) calls these directly.
pub static REAL: [UnixEntry; wire::M4DX_CALL_COUNT as usize] = [
    probe,
    device_create,
    object_release,
    queue_create,
    texture_create,
    swapchain_create,
    swapchain_present,
    queue_submit,
    fence_create,
    queue_signal,
    queue_wait,
    fence_get,
    fence_wait,
    debug_read_pixel,
    buffer_create,
    rootsig_create,
    pipeline_create_graphics,
    sampler_create,
    view_create,
    pipeline_create_compute,
    heap_create,
    allocation_info,
    buffer_view_create,
    swapchain_resize,
    texture_rw,
    allocator_create,
    allocator_reset,
    list_encode,
    list_release,
    gpu_timestamp,
    fence_notify,
    fence_notify_wait,
    stereo_output,
    output_hdr,
    swapchain_colorspace,
    host_memory_in_use,
    upscale_release,
];

// Wire v20, encode at Close (perf plan item A).
unsafe extern "C" fn allocator_create(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_allocator_create_params| {
        p.allocator = 0;
        if queue::encode_at_submit() {
            return STATUS_NOT_SUPPORTED;
        }
        let Some(dev) = (unsafe { handles::device(p.device) }) else { return STATUS_INVALID_HANDLE };
        let Some(a) = queue::Allocator::create(&dev) else { return STATUS_NO_MEMORY };
        p.allocator = handles::into_handle(Object::Allocator(Arc::new(a)));
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn allocator_reset(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_allocator_reset_params| {
        if let Some(a) = unsafe { handles::allocator(p.allocator) } {
            a.reset();
        }
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn list_encode(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_list_encode_params| {
        p.enc = 0;
        let Some(a) = (unsafe { handles::allocator(p.allocator) }) else { return STATUS_INVALID_HANDLE };
        if p.data == 0 || p.size == 0 {
            return STATUS_SUCCESS;
        }
        let bytes = unsafe { std::slice::from_raw_parts(p.data as *const u8, p.size as usize) };
        // M4DX_ENCODE_ASYNC: queue it for the pool (not while capturing: the capture serialises calls).
        if encode_pool::threads() > 0 && !capture::on() {
            p.enc = handles::into_handle(Object::Encoded(a.encode_async(bytes)));
            return STATUS_SUCCESS;
        }
        match a.encode(bytes) {
            Ok(Some(e)) => p.enc = handles::into_handle(Object::Encoded(e)),
            Ok(None) => {}
            // Encode errors surface at submit through the stream path; Close still succeeds.
            Err(e) => log(&format!("list_encode: {e} (the list is encoded at submit)")),
        }
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn upscale_release(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_upscale_release_params| {
        upscale::release(p.feature);
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn list_release(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_list_release_params| {
        if let Some(e) = unsafe { handles::encoded(p.enc) } {
            e.cancel();
        }
        unsafe { handles::release(p.enc) };
        STATUS_SUCCESS
    })
}

/// ID3D12Resource::Write/ReadFromSubresource on a shared-storage texture. The caller (the app)
/// is responsible for the GPU not using the texture meanwhile, as in D3D12.
unsafe extern "C" fn texture_rw(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_texture_rw_params| {
        let Some(t) = (unsafe { handles::texture(p.texture) }) else { return STATUS_INVALID_HANDLE };
        if t.mtl.storageMode() != objc2_metal::MTLStorageMode::Shared || p.data == 0 {
            return STATUS_NOT_SUPPORTED;
        }
        let region = objc2_metal::MTLRegion {
            origin: objc2_metal::MTLOrigin { x: p.x as _, y: p.y as _, z: p.z as _ },
            size: objc2_metal::MTLSize { width: p.w.max(1) as _, height: p.h.max(1) as _, depth: p.d.max(1) as _ },
        };
        let data = std::ptr::NonNull::new(p.data as *mut c_void).unwrap();
        unsafe {
            if p.write != 0 {
                t.mtl.replaceRegion_mipmapLevel_slice_withBytes_bytesPerRow_bytesPerImage(region, p.mip as _, p.slice as _, data, p.row_pitch as _, p.depth_pitch as _);
            } else {
                t.mtl.getBytes_bytesPerRow_bytesPerImage_fromRegion_mipmapLevel_slice(data, p.row_pitch as _, p.depth_pitch as _, region, p.mip as _, p.slice as _);
            }
        }
        STATUS_SUCCESS
    })
}
