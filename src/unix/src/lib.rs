// SPDX-License-Identifier: LGPL-3.0-or-later
//! M4DX unix side, loaded by Wine's ntdll as `m4dxbridge.so` next to `m4dxbridge.dll`.
//!
//! Wine finds the entry points through the exported `__wine_unix_call_funcs` table:
//! the PE side calls entry N with a pointer to the parameter struct for call N.
#![allow(non_camel_case_types, non_upper_case_globals, non_snake_case, dead_code)]

use core::ffi::c_void;
use std::sync::Arc;

use objc2_metal::*;

pub mod clear;
pub mod device;
pub mod dxc;
pub mod dxilconv;
pub mod formats;
pub mod gsemu;
pub mod handles;
pub mod msc;
pub mod pipeline;
pub mod queue;
pub mod resolve;
pub mod shader_cache;
pub mod sig;
pub mod so;
pub mod stats;
pub mod swapchain;
pub mod timestamps;

/// Debug switches read once: `env::var_os` takes a lock and copies (~95 ns under Rosetta), too
/// much for per-draw checks.
pub mod env_flags {
    use std::sync::OnceLock;
    fn flag(cell: &'static OnceLock<bool>, name: &str) -> bool {
        *cell.get_or_init(|| std::env::var_os(name).is_some())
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

type NTSTATUS = u32;
const STATUS_SUCCESS: NTSTATUS = 0;
const STATUS_UNSUCCESSFUL: NTSTATUS = 0xC000_0001;
const STATUS_INVALID_HANDLE: NTSTATUS = 0xC000_0008;
const STATUS_INVALID_PARAMETER: NTSTATUS = 0xC000_000D;
const STATUS_NO_MEMORY: NTSTATUS = 0xC000_0017;
const STATUS_NOT_SUPPORTED: NTSTATUS = 0xC000_00BB;
const STATUS_TIMEOUT: NTSTATUS = 0x0000_0102;

type UnixEntry = unsafe extern "C" fn(*mut c_void) -> NTSTATUS;

fn log(msg: &str) {
    eprintln!("m4dx: {msg}");
}

/// Casts the params pointer and runs `f`; null params are rejected.
fn with<T>(args: *mut c_void, f: impl FnOnce(&mut T) -> NTSTATUS) -> NTSTATUS {
    match unsafe { (args as *mut T).as_mut() } {
        Some(p) => f(p),
        None => STATUS_INVALID_PARAMETER,
    }
}

fn copy_name(dst: &mut [core::ffi::c_char], name: &str) {
    dst.fill(0);
    let n = dst.len() - 1;
    for (d, s) in dst.iter_mut().zip(name.bytes().take(n)) {
        *d = s as _;
    }
}

unsafe extern "C" fn probe(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_probe_params| {
        p.unix_wire_version = wire::M4DX_WIRE_VERSION;
        p.unix_arch = if cfg!(target_arch = "x86_64") { 1 } else if cfg!(target_arch = "aarch64") { 2 } else { 0 };
        let Some(dev) = MTLCreateSystemDefaultDevice() else { return STATUS_NOT_SUPPORTED };
        p.metal4 = dev.supportsFamily(MTLGPUFamily::Metal4) as u32;
        copy_name(&mut p.device_name, &dev.name().to_string());
        if p.wire_version != wire::M4DX_WIRE_VERSION { STATUS_NOT_SUPPORTED } else { STATUS_SUCCESS }
    })
}

unsafe extern "C" fn device_create(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_device_create_params| {
        let Some(d) = device::Device::create() else { return STATUS_NOT_SUPPORTED };
        p.metal4 = d.mtl.supportsFamily(MTLGPUFamily::Metal4) as u32;
        p.dedicated_video_memory = d.mtl.recommendedMaxWorkingSetSize();
        p.timestamp_frequency = d.mtl.queryTimestampFrequency();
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
        if std::env::var_os("M4DX_DUMP_TEXTURES").is_some() {
            device::LIVE_TEXTURES.lock().unwrap().push(Arc::downgrade(&t));
        }
        p.texture = handles::into_handle(Object::Texture(t));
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

unsafe extern "C" fn swapchain_present(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_swapchain_present_params| {
        let Some(sc) = (unsafe { handles::swapchain(p.swapchain) }) else { return STATUS_INVALID_HANDLE };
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
        let lists: &[wire::m4dx_cmd_list] = if p.count == 0 || p.lists == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(p.lists as *const wire::m4dx_cmd_list, p.count as usize) }
        };
        if flog() { eprintln!("FLOG {:.3} submit q={:x} n={} qp={:p}", fnow(), p.queue, lists.len(), &*q as *const _); }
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
        stats::count(stats::QUEUE_SIGNAL, 1);
        let mut st = q.lock(); // keep ordering with submissions
        let ev = f.event();
        if p.value < ev.signaledValue() {
            // A GPU rewind: Metal can't lower an event, so let the queue's earlier work finish and
            // rewind on the CPU (rare: tests, and apps that reuse fences from 0).
            if !q.wait_idle(&st) {
                log("queue Signal with a lower fence value: the queue didn't go idle within 5 s");
            }
            f.cpu_signal(p.value);
            return STATUS_SUCCESS;
        }
        q.flush_for_signal(&mut st);
        q.mtl.signalEvent_value(objc2::runtime::ProtocolObject::from_ref(&*ev), p.value);
        f.note_gpu_signal(&ev, p.value);
        if flog() { eprintln!("FLOG {:.3} signal q={:x} f={:x} v={}", fnow(), p.queue, p.fence, p.value); }
        STATUS_SUCCESS
    })
}

/// TEMP (fence-chain investigation, not for merging): M4DX_FENCE_LOG=1 logs fence waits and signals with times.
pub(crate) fn flog() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_FENCE_LOG").is_ok())
}
pub(crate) fn fnow() -> f64 {
    static B: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let first = B.get().is_none();
    let v = B.get_or_init(std::time::Instant::now).elapsed().as_secs_f64() * 1e3;
    if first {
        unsafe extern "C" { fn CACurrentMediaTime() -> f64; }
        eprintln!("FLOG 0.000 base host={:.6}", unsafe { CACurrentMediaTime() });
    }
    v
}

unsafe extern "C" fn queue_wait(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_queue_fence_params| {
        let Some(f) = (unsafe { handles::fence(p.fence) }) else { return STATUS_INVALID_HANDLE };
        let Some(q) = (unsafe { handles::queue(p.queue) }) else { return STATUS_INVALID_HANDLE };
        let _st = q.lock();
        q.mtl.waitForEvent_value(objc2::runtime::ProtocolObject::from_ref(&*f.event()), p.value);
        if flog() { eprintln!("FLOG {:.3} gpuwait q={:x} f={:x} v={} cur={}", fnow(), p.queue, p.fence, p.value, f.event().signaledValue()); }
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn fence_get(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_fence_get_params| {
        let Some(f) = (unsafe { handles::fence(p.fence) }) else { return STATUS_INVALID_HANDLE };
        p.value = f.event().signaledValue();
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn fence_wait(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_fence_wait_params| {
        let Some(f) = (unsafe { handles::fence(p.fence) }) else { return STATUS_INVALID_HANDLE };
        let ms = if p.timeout_ms == u32::MAX { u64::MAX } else { p.timeout_ms as u64 };
        let t0 = if flog() { Some((fnow(), f.event().signaledValue())) } else { None };
        // A rewind during the wait swaps the event (and releases the old one): wait again on the new one.
        stats::timed(stats::FENCE_WAIT, || loop {
            let e = f.event();
            let reached = e.waitUntilSignaledValue_timeoutMS(p.value, ms);
            let current = f.event();
            if !reached || std::ptr::eq(&*e, &*current) || current.signaledValue() >= p.value {
                p.reached = (reached && current.signaledValue() >= p.value) as u32;
                break;
            }
        });
        if let Some((t, cur)) = t0 { eprintln!("FLOG {:.3} cpuwait f={:x} v={} cur={} ms={:.3} tid={:?}", t, p.fence, p.value, cur, fnow() - t, std::thread::current().id()); }
        if p.reached != 0 { STATUS_SUCCESS } else { STATUS_TIMEOUT }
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
        p.buffer = handles::into_handle(Object::Buffer(Arc::new(b)));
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
        match stats::timed(stats::PSO_GRAPHICS, || pipeline::Pipeline::create(&dev, p, rs)) {
            Ok(pl) => {
                p.pipeline = handles::into_handle(Object::Pipeline(Arc::new(pl)));
                STATUS_SUCCESS
            }
            Err(e) => {
                log(&format!("graphics pipeline: {e}"));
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
        let whole = p.first_mip == 0
            && (p.mip_count == 0 || p.mip_count == t.mips)
            && p.first_slice == 0
            && (p.slice_count == 0 || p.slice_count == t.array)
            && (p.dxgi_format == 0 || formats::view_format(t.mtl.pixelFormat(), p.dxgi_format) == Some(t.mtl.pixelFormat()))
            && (p.view_type == 0 || device::view_mtl_type(p.view_type) == Some(t.ty))
            && device::view_swizzle(p.dxgi_format, p.swizzle).is_none();
        if whole {
            p.view = 0;
            p.resource_id = t.mtl.gpuResourceID().to_raw();
            return STATUS_SUCCESS;
        }
        let fmt = if p.dxgi_format == 0 { t.dxgi_format } else { p.dxgi_format };
        let Some(v) = device::View::create(&t, fmt, p.first_mip, p.mip_count, p.first_slice, p.slice_count, p.view_type, p.swizzle) else {
            return STATUS_NOT_SUPPORTED;
        };
        p.resource_id = v.mtl.gpuResourceID().to_raw();
        p.view = handles::into_handle(Object::View(Arc::new(v)));
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn pipeline_create_compute(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_pipeline_create_compute_params| {
        let Some(dev) = (unsafe { handles::device(p.device) }) else { return STATUS_INVALID_HANDLE };
        let rs = if p.rootsig != 0 { unsafe { handles::rootsig(p.rootsig) } } else { None };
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
            let Some((desc, ..)) = shape.descriptor() else { return STATUS_NOT_SUPPORTED };
            desc.setStorageMode(objc2_metal::MTLStorageMode::Private);
            dev.mtl.heapTextureSizeAndAlignWithDescriptor(&desc)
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

/// Wine's unix call table. Order must match `enum m4dx_unix_call` in unixcalls.h.
#[unsafe(no_mangle)]
pub static __wine_unix_call_funcs: [UnixEntry; wire::M4DX_CALL_COUNT as usize] = [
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
        match a.encode(bytes) {
            Ok(Some(e)) => p.enc = handles::into_handle(Object::Encoded(e)),
            Ok(None) => {}
            // Encode errors surface at submit through the stream path; Close still succeeds.
            Err(e) => log(&format!("list_encode: {e} (the list is encoded at submit)")),
        }
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn list_release(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_list_release_params| {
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
