// SPDX-License-Identifier: LGPL-3.0-or-later
//! Opaque object handles handed to the PE side.
//!
//! A handle is the address of a leaked `Box<Object>`. Objects are reference-counted
//! internally (`Arc`) where other objects keep them alive; releasing a handle drops only
//! the PE side's reference.
use std::sync::Arc;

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
    let obj = *unsafe { Box::from_raw(h as *mut Object) };
    // GPU resources may still be in use by submitted work: the device frees them later.
    let device = match &obj {
        Object::Buffer(b) => Some(b.device.clone()),
        Object::Texture(t) => Some(t.device.clone()),
        Object::Heap(hp) => Some(hp.device.clone()),
        Object::View(v) => Some(v.texture.device.clone()),
        Object::BufferView(v) => Some(v.buffer.device.clone()),
        // The app's device reference: free what it parked, which would otherwise keep it alive.
        Object::Device(d) => {
            d.drain_released();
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
