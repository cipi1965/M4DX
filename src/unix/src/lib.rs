// SPDX-License-Identifier: LGPL-2.1-or-later
//! M4DX unix side, loaded by Wine's ntdll as `m4dxbridge.so` next to `m4dxbridge.dll`.
//!
//! Wine finds the entry points through the exported `__wine_unix_call_funcs` table:
//! the PE side calls entry N with a pointer to the parameter struct for call N.
#![allow(non_camel_case_types, non_upper_case_globals, non_snake_case, dead_code)]

use core::ffi::c_void;
use std::sync::Arc;

use objc2_metal::*;

pub mod device;
pub mod formats;
pub mod handles;
pub mod msc;
pub mod pipeline;
pub mod queue;
pub mod swapchain;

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
        copy_name(&mut p.name, &d.mtl.name().to_string());
        p.device = handles::into_handle(Object::Device(Arc::new(d)));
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
        let Some(t) = device::Texture::create(&dev, p.width, p.height, p.dxgi_format, p.flags, p.mip_levels, p.array_size) else {
            return STATUS_NOT_SUPPORTED;
        };
        p.resource_id = t.mtl.gpuResourceID().to_raw();
        p.texture = handles::into_handle(Object::Texture(Arc::new(t)));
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
                for (i, bb) in sc.back_buffers.iter().enumerate() {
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
        match sc.present(p.index, p.sync_interval) {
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
        match q.submit(lists) {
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
            f.event.setSignaledValue(p.value);
            return STATUS_SUCCESS;
        }
        let Some(q) = (unsafe { handles::queue(p.queue) }) else { return STATUS_INVALID_HANDLE };
        let _st = q.lock(); // keep ordering with submissions
        q.mtl.signalEvent_value(objc2::runtime::ProtocolObject::from_ref(&*f.event.0), p.value);
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn queue_wait(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_queue_fence_params| {
        let Some(f) = (unsafe { handles::fence(p.fence) }) else { return STATUS_INVALID_HANDLE };
        let Some(q) = (unsafe { handles::queue(p.queue) }) else { return STATUS_INVALID_HANDLE };
        let _st = q.lock();
        q.mtl.waitForEvent_value(objc2::runtime::ProtocolObject::from_ref(&*f.event.0), p.value);
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn fence_get(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_fence_get_params| {
        let Some(f) = (unsafe { handles::fence(p.fence) }) else { return STATUS_INVALID_HANDLE };
        p.value = f.event.signaledValue();
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn fence_wait(args: *mut c_void) -> NTSTATUS {
    with(args, |p: &mut wire::m4dx_fence_wait_params| {
        let Some(f) = (unsafe { handles::fence(p.fence) }) else { return STATUS_INVALID_HANDLE };
        let ms = if p.timeout_ms == u32::MAX { u64::MAX } else { p.timeout_ms as u64 };
        p.reached = f.event.waitUntilSignaledValue_timeoutMS(p.value, ms) as u32;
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
        let Some(b) = device::Buffer::create(&dev, p.size, p.heap) else { return STATUS_NO_MEMORY };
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
        match pipeline::Pipeline::create(&dev, p, rs) {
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
            && (p.dxgi_format == 0 || p.dxgi_format == t.dxgi_format)
            && (p.is_array != 0) == (t.array > 1);
        if whole {
            p.view = 0;
            p.resource_id = t.mtl.gpuResourceID().to_raw();
            return STATUS_SUCCESS;
        }
        let fmt = if p.dxgi_format == 0 { t.dxgi_format } else { p.dxgi_format };
        let Some(v) = device::View::create(&t, fmt, p.first_mip, p.mip_count, p.first_slice, p.slice_count, p.is_array != 0) else {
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
        match pipeline::ComputePipeline::create(&dev, p, rs) {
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
];
