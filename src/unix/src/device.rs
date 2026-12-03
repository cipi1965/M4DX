// SPDX-License-Identifier: LGPL-2.1-or-later
//! Device, committed textures and fences.
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::*;

use crate::formats::mtl_format;
use crate::wire;

/// Metal objects used here are thread-safe for the way the layer uses them
/// (each mutable piece of state is behind a Mutex).
pub struct Mtl<T: ?Sized>(pub Retained<T>);
unsafe impl<T: ?Sized> Send for Mtl<T> {}
unsafe impl<T: ?Sized> Sync for Mtl<T> {}
impl<T: ?Sized> std::ops::Deref for Mtl<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

pub struct Device {
    pub mtl: Mtl<ProtocolObject<dyn MTLDevice>>,
    /// Every committed resource lives in this set; it is attached to every queue.
    pub residency: Mtl<ProtocolObject<dyn MTLResidencySet>>,
    residency_dirty: AtomicBool,
    debug: Mutex<Option<DebugQueue>>,
}

struct DebugQueue {
    queue: Mtl<ProtocolObject<dyn MTL4CommandQueue>>,
    alloc: Mtl<ProtocolObject<dyn MTL4CommandAllocator>>,
    event: Mtl<ProtocolObject<dyn MTLSharedEvent>>,
    value: u64,
    readback: Mtl<ProtocolObject<dyn MTLBuffer>>,
}

impl Device {
    pub fn create() -> Option<Device> {
        let mtl = MTLCreateSystemDefaultDevice()?;
        let desc = MTLResidencySetDescriptor::new();
        unsafe { desc.setInitialCapacity(1024) };
        let residency = mtl.newResidencySetWithDescriptor_error(&desc).ok()?;
        Some(Device { mtl: Mtl(mtl), residency: Mtl(residency), residency_dirty: AtomicBool::new(false), debug: Mutex::new(None) })
    }

    pub fn add_resident(&self, alloc: &ProtocolObject<dyn MTLAllocation>) {
        self.residency.addAllocation(alloc);
        self.residency_dirty.store(true, Ordering::Release);
    }

    pub fn remove_resident(&self, alloc: &ProtocolObject<dyn MTLAllocation>) {
        self.residency.removeAllocation(alloc);
        self.residency_dirty.store(true, Ordering::Release);
    }

    /// Called before every submission: makes newly created resources resident.
    pub fn commit_residency(&self) {
        if self.residency_dirty.swap(false, Ordering::AcqRel) {
            self.residency.commit();
        }
    }

    /// Test hook: copies one texel to a shared buffer on a private queue and waits for it.
    /// The caller must already have waited for the GPU work that wrote the texture.
    pub fn debug_read_pixel(&self, tex: &Texture, x: u32, y: u32) -> Option<[u8; 4]> {
        let mut guard = self.debug.lock().unwrap();
        if guard.is_none() {
            let queue = self.mtl.newMTL4CommandQueue()?;
            queue.addResidencySet(&self.residency);
            let readback = self.mtl.newBufferWithLength_options(64, MTLResourceOptions::StorageModeShared)?;
            self.add_resident(ProtocolObject::from_ref(&*readback));
            *guard = Some(DebugQueue {
                queue: Mtl(queue),
                alloc: Mtl(self.mtl.newCommandAllocator()?),
                event: Mtl(self.mtl.newSharedEvent()?),
                value: 0,
                readback: Mtl(readback),
            });
        }
        let dq = guard.as_mut().unwrap();
        self.commit_residency();
        dq.alloc.reset();
        let cb = self.mtl.newCommandBuffer()?;
        cb.beginCommandBufferWithAllocator(&dq.alloc);
        let enc = cb.computeCommandEncoder()?;
        unsafe {
            enc.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                &tex.mtl, 0, 0, MTLOrigin { x: x as _, y: y as _, z: 0 }, MTLSize { width: 1, height: 1, depth: 1 },
                &dq.readback, 0, 16, 16,
            );
        }
        enc.endEncoding();
        cb.endCommandBuffer();
        let mut ptr = std::ptr::NonNull::from(&*cb);
        unsafe { dq.queue.commit_count(std::ptr::NonNull::from(&mut ptr), 1) };
        dq.value += 1;
        dq.queue.signalEvent_value(ProtocolObject::from_ref(&*dq.event.0), dq.value);
        if !dq.event.waitUntilSignaledValue_timeoutMS(dq.value, 5000) {
            return None;
        }
        let bytes = unsafe { std::slice::from_raw_parts(dq.readback.contents().as_ptr() as *const u8, 16) };
        Some(match tex.dxgi_format {
            87 | 91 => [bytes[2], bytes[1], bytes[0], bytes[3]], // BGRA -> RGBA
            10 => {
                let h = |i: usize| f16_to_u8(u16::from_le_bytes([bytes[i * 2], bytes[i * 2 + 1]]));
                [h(0), h(1), h(2), h(3)]
            }
            _ => [bytes[0], bytes[1], bytes[2], bytes[3]],
        })
    }
}

fn f16_to_u8(h: u16) -> u8 {
    let exp = ((h >> 10) & 0x1f) as i32;
    let mant = (h & 0x3ff) as f32;
    let v = if exp == 0 { mant / 1024.0 * 2f32.powi(-14) } else { (1.0 + mant / 1024.0) * 2f32.powi(exp - 15) };
    let v = if h & 0x8000 != 0 { -v } else { v };
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

pub struct Texture {
    pub device: std::sync::Arc<Device>,
    pub mtl: Mtl<ProtocolObject<dyn MTLTexture>>,
    pub dxgi_format: u32,
    pub width: u32,
    pub height: u32,
    pub mips: u32,
    pub array: u32,
}

impl Texture {
    pub fn create(device: &std::sync::Arc<Device>, w: u32, h: u32, dxgi_format: u32, flags: u32, mips: u32, array: u32) -> Option<Texture> {
        let fmt = mtl_format(dxgi_format)?;
        let (mips, array) = (mips.max(1), array.max(1));
        let desc = unsafe { MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(fmt, w as _, h as _, false) };
        unsafe { desc.setMipmapLevelCount(mips as _) };
        if array > 1 {
            desc.setTextureType(MTLTextureType::Type2DArray);
            unsafe { desc.setArrayLength(array as _) };
        }
        desc.setStorageMode(MTLStorageMode::Private);
        let mut usage = MTLTextureUsage::ShaderRead;
        if flags & (wire::M4DX_TEXTURE_RENDER_TARGET | wire::M4DX_TEXTURE_DEPTH_STENCIL) != 0 {
            usage |= MTLTextureUsage::RenderTarget;
        }
        if flags & wire::M4DX_TEXTURE_UNORDERED != 0 {
            usage |= MTLTextureUsage::ShaderWrite;
        }
        // Views with another format of the same size class (D3D12 typeless families) need this.
        usage |= MTLTextureUsage::PixelFormatView;
        desc.setUsage(usage);
        let tex = device.mtl.newTextureWithDescriptor(&desc)?;
        device.add_resident(ProtocolObject::from_ref(&*tex));
        Some(Texture { device: device.clone(), mtl: Mtl(tex), dxgi_format, width: w, height: h, mips, array })
    }
}

impl Drop for Texture {
    fn drop(&mut self) {
        // The PE side releases a resource only after the GPU is done with it (D3D12 rule).
        self.device.remove_resident(ProtocolObject::from_ref(&*self.mtl.0));
    }
}

pub struct Fence {
    pub event: Mtl<ProtocolObject<dyn MTLSharedEvent>>,
}

impl Fence {
    pub fn create(device: &Device, initial: u64) -> Option<Fence> {
        let event = device.mtl.newSharedEvent()?;
        event.setSignaledValue(initial);
        Some(Fence { event: Mtl(event) })
    }
}

/// Committed buffer. The D3D12 GPU virtual address is the Metal `gpuAddress`.
pub struct Buffer {
    pub device: std::sync::Arc<Device>,
    pub mtl: Mtl<ProtocolObject<dyn MTLBuffer>>,
    pub gpu_va: u64,
    pub cpu_ptr: u64,
}

impl Buffer {
    pub fn create(device: &std::sync::Arc<Device>, size: u64, heap: u32) -> Option<Buffer> {
        let opts = match heap {
            wire::M4DX_HEAP_UPLOAD => MTLResourceOptions::StorageModeShared | MTLResourceOptions::CPUCacheModeWriteCombined,
            wire::M4DX_HEAP_READBACK => MTLResourceOptions::StorageModeShared,
            _ => MTLResourceOptions::StorageModePrivate,
        } | MTLResourceOptions::HazardTrackingModeUntracked;
        let buf = device.mtl.newBufferWithLength_options(size.max(1) as usize, opts)?;
        device.add_resident(ProtocolObject::from_ref(&*buf));
        let gpu_va = buf.gpuAddress();
        let cpu_ptr = if heap == wire::M4DX_HEAP_DEFAULT { 0 } else { buf.contents().as_ptr() as u64 };
        Some(Buffer { device: device.clone(), mtl: Mtl(buf), gpu_va, cpu_ptr })
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.device.remove_resident(ProtocolObject::from_ref(&*self.mtl.0));
    }
}

/// A texture view (SRV/UAV with another format or a mip/array subrange).
pub struct View {
    pub texture: std::sync::Arc<Texture>,
    pub mtl: Mtl<ProtocolObject<dyn MTLTexture>>,
}

impl View {
    pub fn create(tex: &std::sync::Arc<Texture>, dxgi_format: u32, first_mip: u32, mip_count: u32, first_slice: u32, slice_count: u32, is_array: bool) -> Option<View> {
        let fmt = mtl_format(dxgi_format)?;
        let mips = if mip_count == 0 { tex.mips.saturating_sub(first_mip) } else { mip_count };
        let slices = if slice_count == 0 { tex.array.saturating_sub(first_slice) } else { slice_count };
        let ty = if is_array { MTLTextureType::Type2DArray } else { MTLTextureType::Type2D };
        let v = unsafe {
            tex.mtl.newTextureViewWithPixelFormat_textureType_levels_slices(
                fmt,
                ty,
                objc2_foundation::NSRange::new(first_mip as usize, mips.max(1) as usize),
                objc2_foundation::NSRange::new(first_slice as usize, slices.max(1) as usize),
            )
        }?;
        Some(View { texture: tex.clone(), mtl: Mtl(v) })
    }
}

/// An MTLSamplerState created for argument buffers (D3D12 sampler descriptor).
pub struct Sampler {
    pub mtl: Mtl<ProtocolObject<dyn MTLSamplerState>>,
}

impl Sampler {
    pub fn create(device: &Device, p: &wire::m4dx_sampler_create_params) -> Option<Sampler> {
        let d = MTLSamplerDescriptor::new();
        // D3D12_FILTER: bit 0 mip linear, bit 2 mag linear, bit 4 min linear, 0x40 anisotropic, 0x80 comparison.
        let f = p.filter;
        let aniso = f & 0x40 != 0;
        d.setMinFilter(if f & 0x10 != 0 || aniso { MTLSamplerMinMagFilter::Linear } else { MTLSamplerMinMagFilter::Nearest });
        d.setMagFilter(if f & 0x04 != 0 || aniso { MTLSamplerMinMagFilter::Linear } else { MTLSamplerMinMagFilter::Nearest });
        d.setMipFilter(if f & 0x01 != 0 || aniso { MTLSamplerMipFilter::Linear } else { MTLSamplerMipFilter::Nearest });
        if aniso {
            d.setMaxAnisotropy(p.max_anisotropy.clamp(1, 16) as _);
        }
        let addr = |a: u32| match a {
            1 => MTLSamplerAddressMode::Repeat,
            2 => MTLSamplerAddressMode::MirrorRepeat,
            4 => MTLSamplerAddressMode::ClampToBorderColor,
            5 => MTLSamplerAddressMode::MirrorClampToEdge,
            _ => MTLSamplerAddressMode::ClampToEdge,
        };
        d.setSAddressMode(addr(p.address_u));
        d.setTAddressMode(addr(p.address_v));
        d.setRAddressMode(addr(p.address_w));
        // Metal only has three border colours.
        let b = p.border_color;
        d.setBorderColor(if b[3] == 0.0 { MTLSamplerBorderColor::TransparentBlack } else if b[0] >= 0.5 { MTLSamplerBorderColor::OpaqueWhite } else { MTLSamplerBorderColor::OpaqueBlack });
        d.setLodMinClamp(p.min_lod.max(0.0));
        d.setLodMaxClamp(if p.max_lod.is_finite() { p.max_lod } else { f32::MAX });
        if f & 0x80 != 0 {
            d.setCompareFunction(crate::pipeline::compare(p.comparison_func));
        }
        d.setSupportArgumentBuffers(true);
        let s = device.mtl.newSamplerStateWithDescriptor(&d)?;
        Some(Sampler { mtl: Mtl(s) })
    }
}
