// SPDX-License-Identifier: LGPL-2.1-or-later
//! Device, committed textures and fences.
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::*;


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
    /// Built-in clear kernels, compiled on first use.
    pub clear: std::sync::OnceLock<Result<crate::clear::Kernels, String>>,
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
        Some(Device { mtl: Mtl(mtl), residency: Mtl(residency), residency_dirty: AtomicBool::new(false), debug: Mutex::new(None), clear: std::sync::OnceLock::new() })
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

    /// Debug hook: reads mip 0 / slice 0 of an 8-bit RGBA/BGRA texture as RGBA rows (waits for the
    /// GPU). The caller must already have waited for the GPU work that wrote the texture.
    pub fn debug_read_image(&self, tex: &Texture) -> Option<Vec<u8>> {
        let (w, h) = (tex.width as usize, tex.height as usize);
        let buf = self.mtl.newBufferWithLength_options(w * h * 4, MTLResourceOptions::StorageModeShared)?;
        let queue = self.mtl.newMTL4CommandQueue()?;
        queue.addResidencySet(&self.residency);
        self.add_resident(ProtocolObject::from_ref(&*buf));
        self.commit_residency();
        let alloc = self.mtl.newCommandAllocator()?;
        let event = self.mtl.newSharedEvent()?;
        let cb = self.mtl.newCommandBuffer()?;
        cb.beginCommandBufferWithAllocator(&alloc);
        let enc = cb.computeCommandEncoder()?;
        unsafe {
            enc.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                &tex.mtl, 0, 0, MTLOrigin { x: 0, y: 0, z: 0 }, MTLSize { width: w, height: h, depth: 1 },
                &buf, 0, w * 4, w * h * 4,
            );
        }
        enc.endEncoding();
        cb.endCommandBuffer();
        let mut ptr = std::ptr::NonNull::from(&*cb);
        unsafe { queue.commit_count(std::ptr::NonNull::from(&mut ptr), 1) };
        queue.signalEvent_value(ProtocolObject::from_ref(&*event), 1);
        let ok = event.waitUntilSignaledValue_timeoutMS(1, 5000);
        self.remove_resident(ProtocolObject::from_ref(&*buf));
        if !ok {
            return None;
        }
        let mut px = unsafe { std::slice::from_raw_parts(buf.contents().as_ptr() as *const u8, w * h * 4) }.to_vec();
        if matches!(tex.dxgi_format, 87 | 91) {
            px.chunks_exact_mut(4).for_each(|c| c.swap(0, 2));
        }
        Some(px)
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
    /// Array layers (1 for 3D textures).
    pub array: u32,
    pub depth: u32,
    pub ty: MTLTextureType,
    /// Placed textures keep their heap alive and aren't individually in the residency set.
    pub heap: Option<std::sync::Arc<Heap>>,
}

/// A texture's shape, from D3D12_RESOURCE_DESC.
#[derive(Clone, Copy)]
pub struct TexShape {
    pub dimension: u32, // D3D12_RESOURCE_DIMENSION: 2 = 1D, 3 = 2D, 4 = 3D
    pub width: u32,
    pub height: u32,
    pub depth_or_array: u32,
    pub mips: u32,
    pub samples: u32,
    pub dxgi_format: u32,
    pub flags: u32,
}

impl TexShape {
    pub fn simple_2d(w: u32, h: u32, dxgi_format: u32, flags: u32) -> TexShape {
        TexShape { dimension: 3, width: w, height: h, depth_or_array: 1, mips: 1, samples: 1, dxgi_format, flags }
    }

    /// A Metal descriptor for this shape (storage mode left to the caller).
    pub fn descriptor(&self) -> Option<(Retained<MTLTextureDescriptor>, MTLTextureType, u32, u32)> {
        let fmt = crate::formats::texture_format(self.dxgi_format, self.flags & wire::M4DX_TEXTURE_DEPTH_STENCIL != 0)?;
        let n = self.depth_or_array.max(1);
        let samples = self.samples.max(1);
        let (ty, array, depth) = match self.dimension {
            2 => (if n > 1 { MTLTextureType::Type1DArray } else { MTLTextureType::Type1D }, n, 1),
            4 => (MTLTextureType::Type3D, 1, n),
            _ if samples > 1 => (if n > 1 { MTLTextureType::Type2DMultisampleArray } else { MTLTextureType::Type2DMultisample }, n, 1),
            _ => (if n > 1 { MTLTextureType::Type2DArray } else { MTLTextureType::Type2D }, n, 1),
        };
        let desc = MTLTextureDescriptor::new();
        desc.setTextureType(ty);
        desc.setPixelFormat(fmt);
        unsafe {
            desc.setWidth(self.width.max(1) as _);
            desc.setHeight(if self.dimension == 2 { 1 } else { self.height.max(1) as _ });
            desc.setDepth(depth as _);
            desc.setArrayLength(array as _);
            // Metal 1D textures have no mip chain; D3D12 1D mips are rare, keep level 0 only.
            let mips = if self.dimension == 2 { 1 } else { self.mips.max(1) };
            if mips != self.mips.max(1) {
                eprintln!("m4dx: 1D texture with {} mips: only level 0 is kept", self.mips);
            }
            desc.setMipmapLevelCount(mips as _);
            desc.setSampleCount(samples as _);
        }
        let mut usage = MTLTextureUsage::ShaderRead;
        if self.flags & (wire::M4DX_TEXTURE_RENDER_TARGET | wire::M4DX_TEXTURE_DEPTH_STENCIL) != 0 {
            usage |= MTLTextureUsage::RenderTarget;
        }
        if self.flags & wire::M4DX_TEXTURE_UNORDERED != 0 {
            usage |= MTLTextureUsage::ShaderWrite;
        }
        // Views with another format of the same size class (D3D12 typeless families) need this.
        usage |= MTLTextureUsage::PixelFormatView;
        desc.setUsage(usage);
        desc.setHazardTrackingMode(MTLHazardTrackingMode::Untracked);
        Some((desc, ty, array, depth))
    }
}

impl Texture {
    pub fn create(device: &std::sync::Arc<Device>, w: u32, h: u32, dxgi_format: u32, flags: u32, mips: u32, array: u32) -> Option<Texture> {
        let mut s = TexShape::simple_2d(w, h, dxgi_format, flags);
        s.mips = mips;
        s.depth_or_array = array;
        Texture::create_shaped(device, &s, None)
    }

    /// Committed (heap None) or placed texture.
    pub fn create_shaped(device: &std::sync::Arc<Device>, s: &TexShape, heap: Option<(&std::sync::Arc<Heap>, u64)>) -> Option<Texture> {
        let (desc, ty, array, depth) = s.descriptor()?;
        let tex = match heap {
            Some((h, off)) => {
                desc.setStorageMode(h.mtl.storageMode());
                // Offset/size are validated by Metal against the heap (nil on overflow).
                unsafe { h.mtl.newTextureWithDescriptor_offset(&desc, off as usize) }?
            }
            None => {
                desc.setStorageMode(MTLStorageMode::Private);
                let t = device.mtl.newTextureWithDescriptor(&desc)?;
                device.add_resident(ProtocolObject::from_ref(&*t));
                t
            }
        };
        let mips = tex.mipmapLevelCount() as u32;
        Some(Texture {
            device: device.clone(),
            mtl: Mtl(tex),
            dxgi_format: s.dxgi_format,
            width: s.width,
            height: s.height.max(1),
            mips,
            array,
            depth,
            ty,
            heap: heap.map(|(h, _)| h.clone()),
        })
    }
}

/// ID3D12Heap: a placement MTLHeap.
pub struct Heap {
    pub device: std::sync::Arc<Device>,
    pub mtl: Mtl<ProtocolObject<dyn MTLHeap>>,
    pub kind: u32, // M4DX_HEAP_*
}

pub fn storage_options(kind: u32) -> MTLResourceOptions {
    match kind {
        wire::M4DX_HEAP_UPLOAD => MTLResourceOptions::StorageModeShared | MTLResourceOptions::CPUCacheModeWriteCombined,
        wire::M4DX_HEAP_READBACK => MTLResourceOptions::StorageModeShared,
        _ => MTLResourceOptions::StorageModePrivate,
    }
}

impl Heap {
    pub fn create(device: &std::sync::Arc<Device>, size: u64, kind: u32) -> Option<Heap> {
        let d = MTLHeapDescriptor::new();
        d.setType(MTLHeapType::Placement);
        d.setSize(size.max(1) as usize);
        d.setResourceOptions(storage_options(kind) | MTLResourceOptions::HazardTrackingModeUntracked);
        let h = device.mtl.newHeapWithDescriptor(&d)?;
        device.add_resident(ProtocolObject::from_ref(&*h));
        Some(Heap { device: device.clone(), mtl: Mtl(h), kind })
    }
}

impl Drop for Heap {
    fn drop(&mut self) {
        self.device.remove_resident(ProtocolObject::from_ref(&*self.mtl.0));
    }
}

impl Drop for Texture {
    fn drop(&mut self) {
        // The PE side releases a resource only after the GPU is done with it (D3D12 rule).
        if self.heap.is_none() {
            self.device.remove_resident(ProtocolObject::from_ref(&*self.mtl.0));
        }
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
    pub heap: Option<std::sync::Arc<Heap>>,
}

impl Buffer {
    pub fn create(device: &std::sync::Arc<Device>, size: u64, kind: u32) -> Option<Buffer> {
        let buf = device.mtl.newBufferWithLength_options(size.max(1) as usize, storage_options(kind) | MTLResourceOptions::HazardTrackingModeUntracked)?;
        device.add_resident(ProtocolObject::from_ref(&*buf));
        Some(Buffer::wrap(device, buf, kind, None))
    }

    pub fn create_placed(heap: &std::sync::Arc<Heap>, size: u64, offset: u64) -> Option<Buffer> {
        let opts = storage_options(heap.kind) | MTLResourceOptions::HazardTrackingModeUntracked;
        if offset.checked_add(size)? > heap.mtl.size() as u64 {
            return None;
        }
        let buf = unsafe { heap.mtl.newBufferWithLength_options_offset(size.max(1) as usize, opts, offset as usize) }?;
        Some(Buffer::wrap(&heap.device, buf, heap.kind, Some(heap.clone())))
    }

    fn wrap(device: &std::sync::Arc<Device>, buf: Retained<ProtocolObject<dyn MTLBuffer>>, kind: u32, heap: Option<std::sync::Arc<Heap>>) -> Buffer {
        let gpu_va = buf.gpuAddress();
        let cpu_ptr = if kind == wire::M4DX_HEAP_DEFAULT { 0 } else { buf.contents().as_ptr() as u64 };
        Buffer { device: device.clone(), mtl: Mtl(buf), gpu_va, cpu_ptr, heap }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        if self.heap.is_none() {
            self.device.remove_resident(ProtocolObject::from_ref(&*self.mtl.0));
        }
    }
}

/// A texture view (SRV/UAV with another format or a mip/array subrange).
pub struct View {
    pub texture: std::sync::Arc<Texture>,
    pub mtl: Mtl<ProtocolObject<dyn MTLTexture>>,
}

impl View {
    pub fn create(tex: &std::sync::Arc<Texture>, dxgi_format: u32, first_mip: u32, mip_count: u32, first_slice: u32, slice_count: u32, view_type: u32) -> Option<View> {
        let fmt = crate::formats::view_format(tex.mtl.pixelFormat(), dxgi_format)?;
        let layers = tex.mtl.arrayLength() as u32 * if matches!(tex.ty, MTLTextureType::TypeCube | MTLTextureType::TypeCubeArray) { 6 } else { 1 };
        if first_mip >= tex.mips || first_slice >= layers.max(1) {
            return None;
        }
        let mips = if mip_count == 0 { tex.mips - first_mip } else { mip_count.min(tex.mips - first_mip) };
        let slices = if slice_count == 0 { layers - first_slice } else { slice_count.min(layers - first_slice) };
        let ty = view_mtl_type(view_type).unwrap_or(tex.ty);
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

pub fn view_mtl_type(view_type: u32) -> Option<MTLTextureType> {
    Some(match view_type {
        wire::M4DX_VIEW_1D => MTLTextureType::Type1D,
        wire::M4DX_VIEW_1D_ARRAY => MTLTextureType::Type1DArray,
        wire::M4DX_VIEW_2D => MTLTextureType::Type2D,
        wire::M4DX_VIEW_2D_ARRAY => MTLTextureType::Type2DArray,
        wire::M4DX_VIEW_3D => MTLTextureType::Type3D,
        wire::M4DX_VIEW_CUBE => MTLTextureType::TypeCube,
        wire::M4DX_VIEW_CUBE_ARRAY => MTLTextureType::TypeCubeArray,
        wire::M4DX_VIEW_2D_MS => MTLTextureType::Type2DMultisample,
        _ => return None,
    })
}

/// Writes RGBA rows as a 32-bit BMP (debug captures).
pub fn write_bmp(path: &str, w: u32, h: u32, rgba: &[u8]) -> std::io::Result<()> {
    let size = 54 + rgba.len() as u32;
    let mut out = Vec::with_capacity(size as usize);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(-(h as i32)).to_le_bytes()); // top-down
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&[0; 24]);
    for p in rgba.chunks_exact(4) {
        out.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
    }
    std::fs::write(path, out)
}
