// SPDX-License-Identifier: LGPL-3.0-or-later
//! Opaque object handles handed to the PE side.
//!
//! A handle is the address of a leaked `Box<Object>`. Objects are reference-counted
//! internally (`Arc`) where other objects keep them alive; releasing a handle drops only
//! the PE side's reference.
use std::sync::Arc;

use objc2_metal::MTLTexture as _;

use crate::device::{Buffer, BufferView, Device, Fence, Heap, Sampler, Texture, View};
use crate::pipeline::{ComputePipeline, Pipeline, RootSig};
use crate::queue::Queue;
use crate::swapchain::Swapchain;

pub enum Object {
    Device(Arc<Device>),
    Queue(Arc<Queue>),
    Texture(Arc<Texture>),
    Fence(Arc<Fence>),
    Swapchain(Arc<Swapchain>),
    Buffer(Arc<Buffer>),
    RootSig(Arc<RootSig>),
    Pipeline(Arc<Pipeline>),
    View(Arc<View>),
    Sampler(Arc<Sampler>),
    ComputePipeline(Arc<ComputePipeline>),
    Heap(Arc<Heap>),
    BufferView(Arc<BufferView>),
    Allocator(Arc<crate::queue::Allocator>),
    Encoded(Arc<crate::queue::Encoded>),
}

pub fn into_handle(obj: Object) -> u64 {
    Box::into_raw(Box::new(obj)) as u64
}

/// # Safety
/// `h` must be a live handle returned by `into_handle` and not yet released.
pub unsafe fn get<'a>(h: u64) -> Option<&'a Object> {
    if h == 0 {
        return None;
    }
    unsafe { (h as *const Object).as_ref() }
}

/// # Safety
/// Same as `get`; the handle is invalid afterwards.
pub unsafe fn release(h: u64) {
    if h == 0 {
        return;
    }
    // M4DX_ENCODE_ASYNC: an encode queued before this release may still look the handle up.
    if crate::encode_pool::active()
        && matches!(unsafe { get(h) }, Some(
            Object::Buffer(_)
                | Object::Texture(_)
                | Object::Pipeline(_)
                | Object::ComputePipeline(_)
                | Object::RootSig(_)
                | Object::Heap(_)
                | Object::View(_)
                | Object::BufferView(_)
        ))
        && crate::encode_pool::defer_release(h)
    {
        return;
    }
    unsafe { release_now(h) }
}

/// `release` without the encode pool's deferral.
/// # Safety
/// Same as `release`.
pub(crate) unsafe fn release_now(h: u64) {
    let obj = *unsafe { Box::from_raw(h as *mut Object) };
    // M4DX_STEREO=sbs: the right eye's twins and pipeline variants go with their originals.
    if crate::stereo_sbs::enabled() {
        crate::stereo_sbs::on_release(h, &obj);
    }
    // M4DX_RT_COMPRESS: views of candidate textures.
    match &obj {
        Object::Texture(t) if t.rtc.is_some() => {
            crate::rtc::forget_view(t.mtl.gpuResourceID().to_raw());
            if let Some(w) = t.rtc.as_ref().and_then(|r| r.twin_if_created()) {
                crate::rtc::forget_view(w.gpuResourceID().to_raw());
            }
        }
        Object::View(v) if v.texture.rtc.is_some() => crate::rtc::forget_view(v.mtl.gpuResourceID().to_raw()),
        _ => {}
    }
    // M4DX_UAV_RESOURCE: the handle no longer names a resource.
    if crate::uavres::registry_on() {
        match &obj {
            Object::Buffer(b) => crate::uavres::remove_buffer(h, b.gpu_va),
            Object::Texture(t) => {
                crate::uavres::remove_id(t.mtl.gpuResourceID().to_raw());
                if let Some(w) = t.rtc.as_ref().and_then(|r| r.twin_if_created()) {
                    crate::uavres::remove_id(w.gpuResourceID().to_raw());
                }
            }
            Object::View(v) => crate::uavres::remove_id(v.mtl.gpuResourceID().to_raw()),
            Object::BufferView(v) => crate::uavres::remove_id(v.mtl.gpuResourceID().to_raw()),
            _ => {}
        }
    }
    // M4DX_ENCODE_ASYNC=queue: run the queue's pending submissions first.
    if let Object::Queue(q) = &obj {
        q.drain();
    }
    // A swapchain's queued presents (M4DX_PRESENT_ASYNC) and present thread (M4DX_PRESENT_QUEUE) hold references to it
    // while they run: let them finish, so it is dropped here (as without them).
    if let Object::Swapchain(sc) = &obj {
        sc.queue.drain();
        sc.wait_present_idle();
    }
    // GPU resources may still be in use by submitted work: the device frees them later.
    let device = match &obj {
        // Its command allocators and upload memory go with it, and Metal 4 doesn't keep them for committed work.
        Object::Queue(q) => Some(q.device.clone()),
        Object::Buffer(b) => Some(b.device.clone()),
        Object::Texture(t) => Some(t.device.clone()),
        Object::Heap(hp) => Some(hp.device.clone()),
        Object::View(v) => Some(v.texture.device.clone()),
        Object::BufferView(v) => Some(v.buffer.device.clone()),
        // Nothing else keeps a pipeline state, or a root signature's static-sampler table, for work already committed.
        Object::Pipeline(p) => Some(p.device.clone()),
        Object::ComputePipeline(p) => Some(p.device.clone()),
        Object::RootSig(r) => r.device(),
        // The app's device reference: free what it parked, which would otherwise keep it alive.
        Object::Device(d) => {
            d.drain_released();
            d.commit_residency(); // lets go of what was taken out of the set
            None
        }
        _ => None,
    };
    match device {
        Some(d) => d.release_after_gpu(obj),
        None => drop(obj),
    }
}

macro_rules! getter {
    ($name:ident, $variant:ident, $ty:ty) => {
        /// # Safety
        /// `h` must be a live handle.
        pub unsafe fn $name(h: u64) -> Option<Arc<$ty>> {
            match unsafe { get(h) }? {
                Object::$variant(o) => Some(o.clone()),
                _ => None,
            }
        }
    };
}
getter!(device, Device, Device);
getter!(queue, Queue, Queue);
getter!(texture, Texture, Texture);
getter!(fence, Fence, Fence);
getter!(swapchain, Swapchain, Swapchain);
getter!(buffer, Buffer, Buffer);
getter!(rootsig, RootSig, RootSig);
getter!(pipeline, Pipeline, Pipeline);
getter!(view, View, View);
getter!(sampler, Sampler, Sampler);
getter!(compute_pipeline, ComputePipeline, ComputePipeline);
getter!(heap, Heap, Heap);
getter!(allocator, Allocator, crate::queue::Allocator);
getter!(encoded, Encoded, crate::queue::Encoded);
