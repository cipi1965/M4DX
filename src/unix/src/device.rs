// SPDX-License-Identifier: LGPL-3.0-or-later
//! Device, committed textures and fences.
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use objc2::Message;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::*;


use crate::formats::mtl_format;
use crate::faultlog::Ev;
use crate::wire;

/// Metal objects used here are thread-safe for the way the layer uses them
/// (each mutable piece of state is behind a Mutex).
pub struct Mtl<T: ?Sized>(pub Retained<T>);

impl<T: objc2::Message> Clone for Mtl<T> {
    fn clone(&self) -> Self {
        Mtl(self.0.clone())
    }
}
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
    residency_lock: Mutex<()>,
    debug: Mutex<Option<DebugQueue>>,
    /// Built-in clear kernels, compiled on first use.
    pub clear: std::sync::OnceLock<Result<crate::clear::Kernels, String>>,
    pub rect_clear: std::sync::OnceLock<Result<crate::clear::RectClears, String>>,
    /// Empty fragment function for emulated (mesh) pipelines without a pixel shader, compiled on first use.
    pub null_fragment: std::sync::OnceLock<Result<Mtl<ProtocolObject<dyn MTLFunction>>, String>>,
    /// Shader resolves (MIN/MAX, depth), compiled on first use.
    pub resolves: std::sync::OnceLock<Result<crate::resolve::Resolves, String>>,
    /// Stream-output kernels, compiled on first use.
    pub so_kernels: std::sync::OnceLock<Result<crate::so::Kernels, String>>,
    /// GPU timestamp ring for timestamp queries, created on first use.
    pub timestamps: std::sync::OnceLock<Result<crate::timestamps::Timestamps, String>>,
    /// Scratch colour attachments standing in for null RTVs, by (format, width, height, samples).
    placeholders: Mutex<std::collections::HashMap<(usize, u32, u32, u32), Mtl<ProtocolObject<dyn MTLTexture>>>>,
    /// MSC's tessellator lookup tables (build.rs), uploaded on the first tessellated draw.
    tessellator_tables: std::sync::OnceLock<Option<Mtl<ProtocolObject<dyn MTLBuffer>>>>,
    /// Zeros (`null_vertices`).
    null_vertices: std::sync::OnceLock<Option<Mtl<ProtocolObject<dyn MTLBuffer>>>>,
    /// Every queue's GPU timeline with the last value it has submitted (Queue::create).
    timelines: Mutex<Vec<(std::sync::Arc<crate::gpuevent::Timeline>, std::sync::Arc<std::sync::atomic::AtomicU64>)>>,
    /// Released resources the GPU may still use, each with the (timeline, value) pairs to wait for.
    graveyard: Mutex<Vec<(Parked, Vec<(std::sync::Arc<crate::gpuevent::Timeline>, u64)>)>>,
    /// Clears of new targets (texinit.rs).
    pub texinit: crate::texinit::TexInit,
}

/// A released handle's object waiting for the GPU. Handles are already used from any thread.
struct Parked(#[allow(dead_code)] crate::handles::Object);
unsafe impl Send for Parked {}
unsafe impl Sync for Parked {}

struct DebugQueue {
    queue: Mtl<ProtocolObject<dyn MTL4CommandQueue>>,
    alloc: Mtl<ProtocolObject<dyn MTL4CommandAllocator>>,
    event: Mtl<ProtocolObject<dyn MTLSharedEvent>>,
    value: u64,
    readback: Mtl<ProtocolObject<dyn MTLBuffer>>,
}

impl Device {
    /// A scratch render target of `fmt` for a pass attachment that the pipeline writes but the
    /// app left unbound; its contents are discarded.
    pub fn placeholder(&self, fmt: MTLPixelFormat, w: u32, h: u32, samples: u32) -> Option<Retained<ProtocolObject<dyn MTLTexture>>> {
        let key = (fmt.0, w, h, samples.max(1));
        let mut m = self.placeholders.lock().unwrap();
        if let Some(t) = m.get(&key) {
            return Some(t.0.clone());
        }
        let d = MTLTextureDescriptor::new();
        d.setPixelFormat(fmt);
        unsafe {
            d.setWidth(w.max(1) as _);
            d.setHeight(h.max(1) as _);
            d.setSampleCount(samples.max(1) as _);
        }
        d.setTextureType(if samples > 1 { MTLTextureType::Type2DMultisample } else { MTLTextureType::Type2D });
        // Private rather than memoryless: a memoryless attachment fails the command buffer here.
        d.setStorageMode(MTLStorageMode::Private);
        d.setUsage(MTLTextureUsage::RenderTarget);
        let t = self.mtl.newTextureWithDescriptor(&d)?;
        self.add_resident(ProtocolObject::from_ref(&*t));
        m.insert(key, Mtl(t.clone()));
        Some(t)
    }

    /// The buffer MSC's tessellation emulation reads at kIRRuntimeTessellatorTablesBindPoint
    /// (IRRuntimeLoadTessellatorTables). Without it the tessellator finds no triangles in the
    /// outer rings: only the interior of a patch was drawn.
    pub fn tessellator_tables(&self) -> Option<u64> {
        static TABLES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/tessellator_tables.bin"));
        self.tessellator_tables
            .get_or_init(|| {
                let b = self.mtl.newBufferWithLength_options(TABLES.len(), MTLResourceOptions::StorageModeShared)?;
                unsafe { std::ptr::copy_nonoverlapping(TABLES.as_ptr(), b.contents().as_ptr() as *mut u8, TABLES.len()) };
                self.add_resident(ProtocolObject::from_ref(&*b));
                Some(Mtl(b))
            })
            .as_ref()
            .map(|b| b.0.gpuAddress())
    }

    /// Zeros for vertex-buffer slots without a view, read with stride 0 (D3D12 fetches 0 from a null view), and for a missing
    /// index buffer. Larger than any attribute's offset (D3D12's largest vertex stride is 2048 bytes).
    pub fn null_vertices(&self) -> Option<u64> {
        const SIZE: usize = 4096;
        self.null_vertices
            .get_or_init(|| {
                let b = self.mtl.newBufferWithLength_options(SIZE, MTLResourceOptions::StorageModeShared)?;
                unsafe { std::ptr::write_bytes(b.contents().as_ptr() as *mut u8, 0, SIZE) };
                self.add_resident(ProtocolObject::from_ref(&*b));
                Some(Mtl(b))
            })
            .as_ref()
            .map(|b| b.0.gpuAddress())
    }

    /// Registers a queue's timeline; the queue stores each submitted value in the returned counter.
    pub fn register_timeline(&self, timeline: &std::sync::Arc<crate::gpuevent::Timeline>) -> std::sync::Arc<std::sync::atomic::AtomicU64> {
        let submitted = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mut t = self.timelines.lock().unwrap();
        // Queues that are gone (only this list holds their counter) have nothing left to wait for.
        t.retain(|(_, s)| std::sync::Arc::strong_count(s) > 1);
        t.push((timeline.clone(), submitted.clone()));
        submitted
    }

    /// Drops a released resource once the GPU is done with it. D3D12 requires apps to wait for the
    /// GPU before releasing, but many release right after ExecuteCommandLists and native drivers
    /// keep the memory alive (vkd3d-proton test_resource_retain_workaround). MTL4 command buffers
    /// don't retain resources, so the object waits here until every queue's timeline passes the
    /// value it had submitted at release time.
    pub fn release_after_gpu(&self, obj: crate::handles::Object) {
        match &obj {
            crate::handles::Object::Heap(h) if h.va != 0 => crate::faultlog::rec(Ev::HeapRelease, h.va - h.pad, h.size, 0),
            crate::handles::Object::Buffer(b) => crate::faultlog::rec(Ev::BufRelease, b.gpu_va, b.mtl.length() as u64, 0),
            crate::handles::Object::Texture(t) if t.heap.is_none() => crate::faultlog::rec(Ev::TexRelease, t.mtl.gpuResourceID().to_raw(), MTLResource::allocatedSize(&*t.mtl.0) as u64, 0),
            _ => {}
        }
        let waits: Vec<_> = self
            .timelines
            .lock()
            .unwrap()
            .iter()
            .map(|(e, s)| (e, s.load(Ordering::Acquire)))
            .filter(|(e, v)| e.value() < *v)
            .map(|(e, v)| (e.clone(), v))
            .collect();
        // Only those released with GPU work running: a game releases thousands of unused ones while it precompiles.
        if !waits.is_empty() {
            match &obj {
                crate::handles::Object::Pipeline(p) => crate::faultlog::rec(Ev::PsoRelease, std::sync::Arc::as_ptr(p) as u64, waits.len() as u64, 0),
                crate::handles::Object::ComputePipeline(p) => crate::faultlog::rec(Ev::PsoRelease, std::sync::Arc::as_ptr(p) as u64, waits.len() as u64, 1),
                _ => {}
            }
        }
        let done = {
            let mut g = self.graveyard.lock().unwrap();
            let (done, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut *g).into_iter().partition(|(_, w)| w.iter().all(|(e, v)| e.value() >= *v));
            *g = keep;
            if !waits.is_empty() {
                g.push((Parked(obj), waits));
                done
            } else {
                drop(obj);
                done
            }
        };
        // Dropped outside the lock: a resource's Drop touches the residency set.
        drop(done);
    }

    /// The app released its device: wait (bounded) for the GPU and free every parked resource.
    /// Parked resources hold `Arc<Device>`, so a device whose last act was "submit, then release"
    /// would otherwise keep itself alive (Device -> graveyard -> Parked -> Arc<Device>). If the GPU
    /// doesn't finish within the deadline, the resources are leaked rather than freed under it.
    pub fn drain_released(&self) {
        crate::texinit::finish(self);
        let parked = std::mem::take(&mut *self.graveyard.lock().unwrap());
        if parked.is_empty() {
            return;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let done = parked.iter().all(|(_, waits)| {
            waits.iter().all(|(e, v)| {
                while e.value() < *v {
                    if std::time::Instant::now() >= deadline {
                        return false;
                    }
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
                true
            })
        });
        if done {
            drop(parked);
        } else {
            eprintln!("m4dx: device released with GPU work still pending; leaking {} parked resources", parked.len());
            std::mem::forget(parked);
        }
    }

    /// Frees parked resources whose GPU work has completed (called after each submit).
    pub fn reap_released(&self) {
        let done: Vec<_> = {
            let Ok(mut g) = self.graveyard.try_lock() else { return };
            if g.is_empty() {
                return;
            }
            let (done, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut *g).into_iter().partition(|(_, w)| w.iter().all(|(e, v)| e.value() >= *v));
            *g = keep;
            done
        };
        drop(done);
    }

    pub fn create() -> Option<Device> {
        let mtl = MTLCreateSystemDefaultDevice()?;
        // M4DX_PSO_MAXCONC=1 (off by default): let Metal run more pipeline compiles at once (more
        // compiler service processes; research/pso_stutter.md).
        if std::env::var("M4DX_PSO_MAXCONC").is_ok_and(|v| !v.is_empty() && v != "0") {
            mtl.setShouldMaximizeConcurrentCompilation(true);
            if crate::env_flags::trace() || crate::stats::enabled() {
                eprintln!("m4dx: Metal concurrent compilation tasks: {}", mtl.maximumConcurrentCompilationTaskCount());
            }
        }
        let desc = MTLResidencySetDescriptor::new();
        unsafe { desc.setInitialCapacity(1024) };
        let residency = mtl.newResidencySetWithDescriptor_error(&desc).ok()?;
        Some(Device { mtl: Mtl(mtl), residency: Mtl(residency), residency_dirty: AtomicBool::new(false), residency_lock: Mutex::new(()), debug: Mutex::new(None), clear: std::sync::OnceLock::new(), rect_clear: std::sync::OnceLock::new(), null_fragment: std::sync::OnceLock::new(), resolves: std::sync::OnceLock::new(), so_kernels: std::sync::OnceLock::new(), timestamps: std::sync::OnceLock::new(), placeholders: Mutex::new(std::collections::HashMap::new()), tessellator_tables: std::sync::OnceLock::new(), null_vertices: std::sync::OnceLock::new(), timelines: Mutex::new(Vec::new()), graveyard: Mutex::new(Vec::new()), texinit: Default::default() })
    }

    // add/remove/commit hold residency_lock: with only the dirty flag, a submit on one thread
    // could see the flag already cleared by another thread that hadn't called commit() yet, and
    // run without a resource created just before it (vkd3d-proton test_stress_suballocation_multithread).
    pub fn add_resident(&self, alloc: &ProtocolObject<dyn MTLAllocation>) {
        let _g = self.residency_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.residency.addAllocation(alloc);
        self.residency_dirty.store(true, Ordering::Relaxed);
        crate::calls::n(crate::calls::K::ResidencyAdd, 1);
    }

    pub fn remove_resident(&self, alloc: &ProtocolObject<dyn MTLAllocation>) {
        let _g = self.residency_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.residency.removeAllocation(alloc);
        self.residency_dirty.store(true, Ordering::Relaxed);
        crate::calls::n(crate::calls::K::ResidencyRemove, 1);
    }

    /// Called before every submission: makes newly created resources resident.
    pub fn commit_residency(&self) {
        let _g = self.residency_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.residency_dirty.swap(false, Ordering::Relaxed) {
            crate::calls::n(crate::calls::K::ResidencyCommit, 1);
            crate::stats::timed(crate::stats::RESIDENCY, || self.residency.commit());
        }
    }

    /// Debug hook: reads mip 0 / slice 0 of an 8-bit RGBA/BGRA texture as RGBA rows (waits for the
    /// GPU). The caller must already have waited for the GPU work that wrote the texture.
    /// Reads mip 0 of a 2D texture back as 8-bit RGBA (decoding 10-bit and half-float formats).
    pub fn debug_read_image(&self, tex: &Texture) -> Option<Vec<u8>> {
        let (w, h) = (tex.width as usize, tex.height as usize);
        let f = tex.mtl.pixelFormat();
        let bpp = if f == MTLPixelFormat::RGBA16Float { 8 } else { 4 };
        let raw = self.debug_read_region(tex, 0, 0, MTLOrigin { x: 0, y: 0, z: 0 }, MTLSize { width: w, height: h, depth: 1 }, w * bpp, h)?;
        Some(rgba8_from(f, &raw))
    }

    /// Debug only: copies a region of one subresource into a fresh shared buffer and returns its bytes.
    pub fn debug_read_region(&self, tex: &Texture, mip: u32, slice: u32, origin: MTLOrigin, size: MTLSize, pitch: usize, rows: usize) -> Option<Vec<u8>> {
        let len = pitch * rows * size.depth.max(1);
        let buf = self.mtl.newBufferWithLength_options(len.max(16), MTLResourceOptions::StorageModeShared)?;
        let queue = self.mtl.newMTL4CommandQueue()?;
        queue.addResidencySet(&self.residency);
        self.add_resident(ProtocolObject::from_ref(&*buf));
        self.commit_residency();
        let alloc = self.mtl.newCommandAllocator()?;
        let event = crate::evcount::shared_event(&self.mtl)?;
        let cb = self.mtl.newCommandBuffer()?;
        cb.beginCommandBufferWithAllocator(&alloc);
        let enc = cb.computeCommandEncoder()?;
        unsafe {
            enc.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                &tex.mtl, slice as _, mip as _, origin, size, &buf, 0, pitch, pitch * rows,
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
        Some(unsafe { std::slice::from_raw_parts(buf.contents().as_ptr() as *const u8, len) }.to_vec())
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
                event: Mtl(crate::evcount::shared_event(&self.mtl)?),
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
    /// Views used as render targets in another format (RTV format != resource format), by format.
    pub rt_views: std::sync::Mutex<Vec<(MTLPixelFormat, Mtl<ProtocolObject<dyn MTLTexture>>)>>,
    /// M4DX_RT_COMPRESS candidates (crate::rtc): the profile decision and the ShaderWrite twin.
    pub rtc: Option<Box<crate::rtc::Rtc>>,
    /// At creation no live resource shared this texture's memory: committed, or a target placed where the heap was free.
    /// A clear before its first use then can't overwrite anything (texinit.rs).
    pub alone: bool,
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
        self.descriptor_with(false)
    }

    /// `descriptor`; `compress` (M4DX_RT_COMPRESS, crate::rtc) leaves out ShaderWrite and PixelFormatView,
    /// so Apple GPUs may compress the texture. Only for rtc::candidate shapes.
    pub fn descriptor_with(&self, compress: bool) -> Option<(Retained<MTLTextureDescriptor>, MTLTextureType, u32, u32)> {
        let mut fmt = crate::formats::texture_format(self.dxgi_format, self.flags & wire::M4DX_TEXTURE_DEPTH_STENCIL != 0)?;
        // Typeless R32 UAV textures: base them on R32Uint so atomics work (float views stay possible).
        if self.flags & wire::M4DX_TEXTURE_UNORDERED != 0 && self.dxgi_format == 39 && fmt == MTLPixelFormat::R32Float {
            fmt = MTLPixelFormat::R32Uint;
        }
        let n = self.depth_or_array.max(1);
        let samples = self.samples.max(1);
        let (ty, array, depth) = match self.dimension {
            // 1D textures are height-1 2D textures (Metal 1D textures have no mip levels); every 1D
            // view is a 2D view (view_mtl_type) and shaders see 2D kinds (dxilconv::rw::TEX1D_AS_2D).
            // Without that rewrite: Metal 1D textures, level 0 only.
            2 if crate::dxilconv::tex1d_as_2d() => (if n > 1 { MTLTextureType::Type2DArray } else { MTLTextureType::Type2D }, n, 1),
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
            let mips = if ty == MTLTextureType::Type1D || ty == MTLTextureType::Type1DArray { 1 } else { self.mips.max(1) };
            if mips != self.mips.max(1) {
                eprintln!("m4dx: 1D texture with {} mips: only level 0 is kept", self.mips);
            }
            // D3D12 accepts more mips than the size allows; Metal doesn't.
            let largest = self.width.max(if self.dimension == 2 { 1 } else { self.height }).max(if self.dimension == 4 { depth } else { 1 }).max(1);
            desc.setMipmapLevelCount(mips.min(32 - largest.leading_zeros()) as _);
            desc.setSampleCount(samples as _);
        }
        let mut usage = MTLTextureUsage::ShaderRead;
        if self.flags & (wire::M4DX_TEXTURE_RENDER_TARGET | wire::M4DX_TEXTURE_DEPTH_STENCIL) != 0 {
            usage |= MTLTextureUsage::RenderTarget;
        }
        if self.flags & wire::M4DX_TEXTURE_UNORDERED != 0 && !compress {
            usage |= MTLTextureUsage::ShaderWrite;
            if matches!(fmt, MTLPixelFormat::R32Uint | MTLPixelFormat::R32Sint) {
                usage |= MTLTextureUsage::ShaderAtomic;
            }
        }
        // Views with another format of the same size class (D3D12 typeless families) need this. It
        // turns off lossless compression, so M4DX_TEX_USAGE_NARROW=<level> leaves it out where no view
        // can reinterpret (formats::needs_format_view).
        if !compress && crate::formats::needs_format_view(self.dxgi_format, fmt, self.flags) {
            usage |= MTLTextureUsage::PixelFormatView;
        }
        desc.setUsage(usage);
        desc.setHazardTrackingMode(MTLHazardTrackingMode::Untracked);
        Some((desc, ty, array, depth))
    }
}

impl Texture {
    /// The texture to attach for a render-target view in `dxgi_format`: the texture itself, or a
    /// cached view of it when the RTV reinterprets the format (e.g. an sRGB RTV of a UNORM resource).
    pub fn attachment(&self, dxgi_format: u32) -> Retained<ProtocolObject<dyn MTLTexture>> {
        let base = self.mtl.pixelFormat();
        let Some(fmt) = crate::formats::mtl_format(dxgi_format).filter(|f| *f != base && !crate::formats::is_depth(base)) else {
            return self.mtl.0.clone();
        };
        reinterpret_check(&self.mtl, fmt);
        let mut views = self.rt_views.lock().unwrap();
        if let Some((_, v)) = views.iter().find(|(f, _)| *f == fmt) {
            return v.0.clone();
        }
        match self.mtl.newTextureViewWithPixelFormat(fmt) {
            Some(v) => {
                views.push((fmt, Mtl(v.clone())));
                v
            }
            None => self.mtl.0.clone(),
        }
    }

    pub fn create(device: &std::sync::Arc<Device>, w: u32, h: u32, dxgi_format: u32, flags: u32, mips: u32, array: u32) -> Option<Texture> {
        let mut s = TexShape::simple_2d(w, h, dxgi_format, flags);
        s.mips = mips;
        s.depth_or_array = array;
        Texture::create_shaped(device, &s, None)
    }

    /// Committed (heap None) or placed texture.
    pub fn create_shaped(device: &std::sync::Arc<Device>, s: &TexShape, heap: Option<(&std::sync::Arc<Heap>, u64)>) -> Option<Texture> {
        // M4DX_RT_COMPRESS: candidates the profile says never become UAVs are created compressed.
        let mut rtc = if crate::rtc::mode() != 0 { crate::rtc::decide(&device.mtl, s) } else { None };
        let mut twin = None;
        if let Some(r) = rtc.as_mut().filter(|_| crate::rtc::self_on()) {
            r.twin_or_uncompressed(device);
            twin = r.twin_if_created().map(|t| t.retain());
        }
        let t = Texture::create_with(device, s, heap, rtc);
        if let (None, Some(w)) = (&t, twin) {
            device.remove_resident(ProtocolObject::from_ref(&*w));
        }
        t
    }

    fn create_with(device: &std::sync::Arc<Device>, s: &TexShape, heap: Option<(&std::sync::Arc<Heap>, u64)>, rtc: Option<crate::rtc::Rtc>) -> Option<Texture> {
        let (desc, ty, array, depth) = s.descriptor_with(rtc.as_ref().is_some_and(|r| r.compressed))?;
        let tex = match heap {
            Some((h, off)) => {
                let hm = h.mtl.as_ref()?; /* no textures in host heaps */
                desc.setStorageMode(hm.storageMode());
                desc.setCpuCacheMode(hm.cpuCacheMode());
                // Offset/size are validated by Metal against the heap (nil on overflow).
                if off >= h.size {
                    return None;
                }
                unsafe { hm.newTextureWithDescriptor_offset(&desc, (off + h.pad) as usize) }?
            }
            None => {
                // Textures in CPU-visible custom heaps are shared, so Read/WriteToSubresource can use
                // replaceRegion/getBytes (not possible for depth or MSAA: those stay private).
                let cpu = s.flags & wire::M4DX_TEXTURE_CPU_ACCESS != 0;
                desc.setStorageMode(if cpu { MTLStorageMode::Shared } else { MTLStorageMode::Private });
                let t = match device.mtl.newTextureWithDescriptor(&desc) {
                    Some(t) => t,
                    None if cpu => {
                        desc.setStorageMode(MTLStorageMode::Private);
                        device.mtl.newTextureWithDescriptor(&desc)?
                    }
                    None => return None,
                };
                device.add_resident(ProtocolObject::from_ref(&*t));
                crate::faultlog::rec(Ev::TexNew, t.gpuResourceID().to_raw(), MTLResource::allocatedSize(&*t) as u64, s.dxgi_format as u64);
                t
            }
        };
        let mips = tex.mipmapLevelCount() as u32;
        let alone = heap.is_none_or(|(h, off)| {
            let len = device.mtl.heapTextureSizeAndAlignWithDescriptor(&desc).size as u64;
            let target = s.flags & (wire::M4DX_TEXTURE_RENDER_TARGET | wire::M4DX_TEXTURE_DEPTH_STENCIL) != 0;
            // Not in CPU-visible heaps: the CPU may write there, through a buffer placed over the texture later, before the
            // clear runs. Shared textures aren't compressed, so their zeroed memory reads as zeros without it.
            let free = target && h.kind == wire::M4DX_HEAP_DEFAULT && h.is_free(off, len);
            h.occupy(&*tex as *const _ as *const u8 as usize, off, len);
            free
        });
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
            rt_views: Default::default(),
            rtc: rtc.map(Box::new),
            alone,
        })
    }
}

/// ID3D12Heap: a placement MTLHeap.
pub struct Heap {
    pub device: std::sync::Arc<Device>,
    /// None for a heap over application memory (`host`).
    pub mtl: Option<Mtl<ProtocolObject<dyn MTLHeap>>>,
    /// OpenExistingHeapFromAddress: the wrapped memory (placed buffers are no-copy buffers into it).
    pub host: u64,
    pub kind: u32, // M4DX_HEAP_*
    /// D3D12 places resources at 64 KiB-aligned GPU addresses (apps and vkd3d's
    /// test_suballocate_va_alignment rely on it); a Metal heap starts on a 16 KiB page. The heap is
    /// 64 KiB larger and every placement is shifted by `pad` so heap offset 0 is 64 KiB aligned.
    /// Placed textures need at most 2 KiB alignment (M5 Max), so the shift keeps them valid.
    pub pad: u64,
    /// Size the application asked for.
    pub size: u64,
    /// GPU address of heap offset 0 (base + pad); 0 for host heaps. Frame capture/replay maps VAs with it.
    pub va: u64,
    /// The memory of every live placed resource: Metal object address -> (start, end) offsets.
    ranges: Mutex<std::collections::HashMap<usize, (u64, u64)>>,
}

pub fn storage_options(kind: u32) -> MTLResourceOptions {
    match kind {
        // Frame capture reads upload memory back on the CPU (diffs), which is very slow when write-combined.
        wire::M4DX_HEAP_UPLOAD if crate::capture::on() => MTLResourceOptions::StorageModeShared,
        wire::M4DX_HEAP_UPLOAD => MTLResourceOptions::StorageModeShared | MTLResourceOptions::CPUCacheModeWriteCombined,
        wire::M4DX_HEAP_READBACK => MTLResourceOptions::StorageModeShared,
        _ => MTLResourceOptions::StorageModePrivate,
    }
}

impl Heap {
    pub fn create(device: &std::sync::Arc<Device>, size: u64, kind: u32) -> Option<Heap> {
        const VA_ALIGN: u64 = 64 * 1024;
        let d = MTLHeapDescriptor::new();
        d.setType(MTLHeapType::Placement);
        d.setSize((size.max(1) + VA_ALIGN) as usize);
        let opts = storage_options(kind) | MTLResourceOptions::HazardTrackingModeUntracked;
        d.setResourceOptions(opts);
        let h = device.mtl.newHeapWithDescriptor(&d)?;
        // The heap's base address: a probe buffer at offset 0.
        let base = unsafe { h.newBufferWithLength_options_offset(256, opts, 0) }.map_or(0, |b| b.gpuAddress());
        let pad = base.next_multiple_of(VA_ALIGN) - base;
        device.add_resident(ProtocolObject::from_ref(&*h));
        crate::faultlog::rec(Ev::HeapNew, base, d.size() as u64, kind as u64);
        Some(Heap { device: device.clone(), mtl: Some(Mtl(h)), host: 0, kind, pad, size: size.max(1), va: base + pad, ranges: Default::default() })
    }

    /// A heap over existing application memory (Wine shares the address space): nothing is
    /// allocated; placed buffers wrap the pages with no copy.
    pub fn create_host(device: &std::sync::Arc<Device>, ptr: u64, size: u64, kind: u32) -> Option<Heap> {
        if ptr == 0 || ptr % HOST_PAGE != 0 || size == 0 {
            return None;
        }
        *host_heaps().entry(ptr).or_default() += 1;
        Some(Heap { device: device.clone(), mtl: None, host: ptr, kind, pad: 0, size, va: 0, ranges: Default::default() })
    }

    /// Records a placed resource's memory.
    fn occupy(&self, key: usize, off: u64, len: u64) {
        self.ranges.lock().unwrap_or_else(|e| e.into_inner()).insert(key, (off, off + len.max(1)));
    }

    /// No live resource overlaps this memory.
    fn is_free(&self, off: u64, len: u64) -> bool {
        !self.ranges.lock().unwrap_or_else(|e| e.into_inner()).values().any(|&(a, b)| a < off + len.max(1) && off < b)
    }

    /// The memory of the live placed resources, merged where gaps are smaller than `gap` (frame capture).
    pub fn used_ranges(&self, gap: u64) -> Vec<(u64, u64)> {
        let mut v: Vec<(u64, u64)> = self.ranges.lock().unwrap_or_else(|e| e.into_inner()).values().copied().collect();
        v.sort_unstable();
        let mut out: Vec<(u64, u64)> = Vec::new();
        for (a, b) in v {
            let b = b.min(self.size);
            match out.last_mut() {
                Some(l) if a <= l.1 + gap => l.1 = l.1.max(b),
                _ if a < b => out.push((a, b)),
                _ => {}
            }
        }
        out
    }

    fn vacate(&self, key: usize) {
        self.ranges.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
    }
}

/// Heaps over application memory that exist (released ones waiting for the GPU too), by address.
fn host_heaps() -> std::sync::MutexGuard<'static, std::collections::BTreeMap<u64, usize>> {
    static H: Mutex<std::collections::BTreeMap<u64, usize>> = Mutex::new(std::collections::BTreeMap::new());
    H.lock().unwrap_or_else(|e| e.into_inner())
}

/// M4DX_CALL_HOST_MEMORY_IN_USE: a heap over the memory at `ptr` still exists. No: `dev`'s residency set doesn't hold its buffers either.
pub fn host_memory_in_use(dev: Option<&Device>, ptr: u64) -> bool {
    if let Some(d) = dev {
        d.reap_released();
    }
    let used = host_heaps().contains_key(&ptr);
    if let (false, Some(d)) = (used, dev) {
        d.commit_residency(); // the set keeps what was taken out of it until then
    }
    used
}

/// Apple Silicon page size: no-copy buffers must start on one.
const HOST_PAGE: u64 = 16384;

impl Drop for Heap {
    fn drop(&mut self) {
        if let Some(m) = &self.mtl {
            self.device.remove_resident(ProtocolObject::from_ref(&*m.0));
            crate::faultlog::rec(Ev::HeapFree, self.va - self.pad, m.size() as u64, 0);
        }
        if self.host != 0 {
            let mut h = host_heaps();
            if let Some(n) = h.get_mut(&self.host) {
                *n -= 1;
                if *n == 0 {
                    h.remove(&self.host);
                }
            }
        }
    }
}

impl Drop for Texture {
    fn drop(&mut self) {
        if let Some(h) = &self.heap {
            h.vacate(&*self.mtl.0 as *const _ as *const u8 as usize);
        }
        // The PE side releases a resource only after the GPU is done with it (D3D12 rule).
        if self.heap.is_none() {
            self.device.remove_resident(ProtocolObject::from_ref(&*self.mtl.0));
            crate::faultlog::rec(Ev::TexFree, self.mtl.gpuResourceID().to_raw(), MTLResource::allocatedSize(&*self.mtl.0) as u64, 0);
        }
        if let Some(t) = self.rtc.as_ref().and_then(|r| r.twin_if_created()) {
            self.device.remove_resident(ProtocolObject::from_ref(t));
        }
    }
}

/// An ID3D12Fence. D3D12 lets the CPU signal a lower value (a rewind), which an MTLSharedEvent
/// ignores; a rewind therefore swaps in a fresh event at the lower value. The old event is
/// signalled to u64::MAX so GPU work still waiting on it can't hang.
pub struct Fence {
    state: std::sync::Arc<Mutex<FenceState>>,
    device: Mtl<ProtocolObject<dyn MTLDevice>>,
    /// M4DX_TS_MODE=cpu: the (`epoch` + 1, value) of the last FENCE_GET that ran `timestamps::drain` after
    /// seeing it. The same pair seen again needs no drain (the jobs it covers ran then), so an app polling a
    /// fence (UE's RHI interrupt thread) doesn't take the timestamp lock on every poll (Satisfactory).
    pub drained: (std::sync::atomic::AtomicU64, std::sync::atomic::AtomicU64),
}

pub struct FenceState {
    event: Mtl<ProtocolObject<dyn MTLSharedEvent>>,
    /// `event` was handed out (`Fence::event`): a queue Wait may be called on it, so a rewind has to keep it going.
    handed: bool,
    /// How many rewinds replaced `event`.
    epoch: u64,
    /// The highest value a rewind took back since `look` was last asked for it: SetEventOnCompletion's events for it are due.
    passed: u64,
    /// GPU signals of the fence's shared events, this one or a replaced one, that haven't landed yet (`settle`).
    pending: Vec<GpuSignal>,
    /// Values with a waiter wake (FENCE_NOTIFY) pending on `event`, one entry per request (pruned
    /// as they're reached), so a rewind can move them to the fresh event.
    watches: Vec<u64>,
    /// M4DX_GPU_EVENT (crate::gpuevent): the fence's non-shared event for queue Waits. A CPU Signal starts a
    /// fresh one.
    gpu: Option<GpuEvent>,
    /// A queue Wait came for a value the fence didn't have yet: queues signal the shared event on the GPU from now on.
    queue_waited: bool,
    /// M4DX_GPU_EVENT: values queues will forward into `event` once their timeline gets there, one entry each, with the
    /// `epoch` their Signals were called in (`asked`).
    fwd: Vec<(u64, u64)>,
    /// M4DX_GPU_EVENT: values of queue Waits encoded on `event` before it had them (pruned as it gets them).
    gpu_waits: Vec<u64>,
    /// Events a rewind replaced while GPU signals or forwards were outstanding. GPU Waits may still be encoded on them, so
    /// they get every value the fence takes from then on.
    retired: Vec<Retired>,
    /// Values of queue Signals called but not encoded yet (M4DX_ENCODE_ASYNC=queue: on the queue's thread), one entry
    /// each, with the `epoch` of the call (`release_waiters` and `let_go` wait for them too).
    queued: Vec<(u64, u64)>,
    /// CPU threads in `cpu_wait`: (id, value, whether the fence had the value before a rewind).
    cpu_waits: Vec<(u64, u64, bool)>,
}

/// A GPU signal of a fence's shared event: it lands when the signalling queue's timeline reaches `at`, the last commit
/// before it. Known from the timeline and not from the event itself, which the CPU may raise too.
struct GpuSignal {
    /// Encoded behind a queue Wait no commit follows, which it may or may not wait for (M4DX_GPU_EVENT=0; with it an empty
    /// commit goes between): the timeline says nothing about it, only the event it is encoded on does, and the CPU
    /// leaves that one alone after a rewind (`raise_retired`).
    on: Option<Mtl<ProtocolObject<dyn MTLSharedEvent>>>,
    value: u64,
    tl: std::sync::Arc<crate::gpuevent::Timeline>,
    at: u64,
    /// `FenceState::epoch` of the event it is encoded on.
    epoch: u64,
    /// `FenceState::epoch` when the app called the Signal, lower than `epoch` if a rewind came before the encoding.
    asked: u64,
}

impl GpuSignal {
    fn landed(&self) -> bool {
        match &self.on {
            Some(ev) => ev.signaledValue() >= self.value,
            None => self.tl.reached(self.at),
        }
    }
}

struct Retired {
    ev: Mtl<ProtocolObject<dyn MTLSharedEvent>>,
    epoch: u64,
}

fn raise(ev: &ProtocolObject<dyn MTLSharedEvent>, value: u64) {
    if ev.signaledValue() < value {
        ev.setSignaledValue(value);
    }
}

impl FenceState {
    /// The fence takes `value`: GPU Waits on replaced events see it too.
    fn raise_retired(&self, value: u64) {
        for r in &self.retired {
            if !self.pending.iter().any(|p| p.on.is_some() && p.epoch == r.epoch) {
                raise(&r.ev, value);
            }
        }
    }

    /// Lands the GPU signals whose queue has passed them, once each: the fence takes their values, also when a rewind
    /// replaced the event they are encoded on. Runs before a rewind too, so a signal that came first can't undo it.
    fn settle(&mut self) {
        let mut top = None;
        self.pending.retain(|p| {
            let landed = p.landed();
            if landed {
                top = top.max(Some(p.value));
            }
            !landed
        });
        let Some(top) = top else { return };
        raise(&self.event, top);
        self.raise_retired(top);
        self.let_go();
    }

    /// Replaced events go to u64::MAX once nothing the queues were asked for before the rewind is still to come: no
    /// queued Signal, no GPU signal and no forward. One of them may be what a Wait encoded there is for.
    fn let_go(&mut self) {
        let (pending, fwd, queued) = (&self.pending, &self.fwd, &self.queued);
        self.retired.retain(|r| {
            let keep = pending.iter().any(|p| p.asked <= r.epoch) || fwd.iter().chain(queued).any(|&(_, e)| e <= r.epoch);
            if !keep {
                r.ev.setSignaledValue(u64::MAX);
            }
            keep
        });
    }

    /// The epoch in which the app called the Signal of `value` that is being encoded now: still in `queued` if a queue's thread
    /// encodes it. The oldest one if there are several, so a replaced event is rather let go late than early.
    fn asked(&self, value: u64) -> u64 {
        self.queued.iter().filter(|q| q.0 == value).map(|q| q.1).min().unwrap_or(self.epoch)
    }

    /// Whether a GPU signal of at least `value` is encoded on the current event.
    fn encoded(&self, value: u64) -> bool {
        self.pending.iter().any(|p| p.epoch == self.epoch && p.value >= value)
    }
}

/// M4DX_GPU_EVENT: a fence's non-shared event. Only one queue (`owner`) signals it, so its signals land in
/// that queue's order: a value other queues or the CPU set reaches the fence through the forward to the
/// shared event alone. If a GPU event took signals from two queues, one released through a forward could
/// land after a higher one and lower it under a Wait (vkd3d test_fence_ping_pong_deadlock_stress).
struct GpuEvent {
    ev: Mtl<ProtocolObject<dyn MTLEvent>>,
    /// The GPU signals the owner issued on it, (value, `gate::next_seq` of the call or 0 once encoded), in call order
    /// (pruned once the shared event has the value).
    promised: Vec<(u64, u64)>,
    /// The queue (address) that signals it.
    owner: usize,
    /// Another queue signalled the fence too: no new Waits on this event.
    multi: bool,
}

/// The process-wide wake count of the PE side's fence-event thread (FENCE_NOTIFY / FENCE_NOTIFY_WAIT).
static WAKE_SEQ: Mutex<u64> = Mutex::new(0);
static WAKE_CV: std::sync::Condvar = std::sync::Condvar::new();

fn wake_waiter() {
    *WAKE_SEQ.lock().unwrap_or_else(|e| e.into_inner()) += 1;
    WAKE_CV.notify_all();
}

/// M4DX_WAIT_GATE: the wake count of queue threads holding an ID3D12CommandQueue::Wait on the CPU
/// (crate::gate). Bumped when a fence is signalled from the CPU, when a GPU signal is encoded,
/// and when a watched value is reached.
static GATE_SEQ: Mutex<u64> = Mutex::new(0);
static GATE_CV: std::sync::Condvar = std::sync::Condvar::new();

pub(crate) fn gate_seq() -> u64 {
    *GATE_SEQ.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn gate_wake() {
    if crate::gate::on() || cfg!(test) {
        *GATE_SEQ.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        GATE_CV.notify_all();
    }
}

/// Blocks until the gate wake count differs from `seen` or `timeout` passes.
pub(crate) fn gate_wait_change(seen: u64, timeout: std::time::Duration) {
    let g = GATE_SEQ.lock().unwrap_or_else(|e| e.into_inner());
    if *g == seen {
        let _ = GATE_CV.wait_timeout(g, timeout);
    }
}

/// Runs `f` on the fence listener's queue once `event` reaches `value` (at once if it already has).
pub(crate) fn listen(event: &ProtocolObject<dyn MTLSharedEvent>, value: u64, f: impl Fn() + 'static) {
    let block = block2::RcBlock::new(move |_ev: std::ptr::NonNull<ProtocolObject<dyn MTLSharedEvent>>, _value: u64| f());
    unsafe { event.notifyListener_atValue_block(&fence_listener().0, value, block2::RcBlock::as_ptr(&block)) };
}

/// Bumps the gate wake count once `event` reaches `value`.
pub(crate) fn gate_watch(event: &ProtocolObject<dyn MTLSharedEvent>, value: u64) {
    listen(event, value, gate_wake);
}

/// Wakes the fence-event thread once `event` reaches `value` (at once if it already has).
fn watch(event: &ProtocolObject<dyn MTLSharedEvent>, value: u64) {
    listen(event, value, wake_waiter);
}

/// FENCE_NOTIFY_WAIT: blocks until the wake count differs from `seen` or `timeout_ms` passes
/// (u32::MAX: no timeout). Returns the count now and whether it changed.
pub fn wait_waiter_wake(seen: u64, timeout_ms: u32) -> (u64, bool) {
    let deadline = (timeout_ms != u32::MAX).then(|| std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms as u64));
    let mut seq = WAKE_SEQ.lock().unwrap_or_else(|e| e.into_inner());
    while *seq == seen {
        match deadline {
            None => seq = WAKE_CV.wait(seq).unwrap_or_else(|e| e.into_inner()),
            Some(d) => {
                let now = std::time::Instant::now();
                if now >= d {
                    return (*seq, false);
                }
                seq = WAKE_CV.wait_timeout(seq, d - now).unwrap_or_else(|e| e.into_inner()).0;
            }
        }
    }
    (*seq, true)
}

/// Listener for forwarding GPU signals across a fence rewind (see Fence::cpu_signal).
pub(crate) fn fence_listener() -> &'static Mtl<MTLSharedEventListener> {
    static L: std::sync::OnceLock<Mtl<MTLSharedEventListener>> = std::sync::OnceLock::new();
    L.get_or_init(|| Mtl(MTLSharedEventListener::new()))
}

/// How long `Fence::release_waiters` waits for a released fence's pending GPU signals before letting its waiters go
/// anyway: only a backstop against a deadlock (a pending Signal behind a GPU Wait only the release ends; Metal drops
/// such a wait after ~4 s itself). Shorter, it fired under a long GPU backlog and let Waits through early again
/// (asynccomputetest queues 48 frames at once).
const RELEASE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// ID3D12Fences alive (each holds one MTLSharedEvent; M4DX_WAIT_CHECK's census).
pub static FENCES_LIVE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl Drop for Fence {
    fn drop(&mut self) {
        FENCES_LIVE.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Fence {
    pub fn create(device: &Device, initial: u64) -> Option<Fence> {
        Self::with_mtl(&device.mtl.0, initial)
    }

    pub(crate) fn with_mtl(device: &Retained<ProtocolObject<dyn MTLDevice>>, initial: u64) -> Option<Fence> {
        let event = crate::evcount::shared_event(device)?;
        FENCES_LIVE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        event.setSignaledValue(initial);
        let st = FenceState { event: Mtl(event), handed: false, epoch: 0, passed: 0, pending: Vec::new(), watches: Vec::new(), gpu: None, queue_waited: false, fwd: Vec::new(), gpu_waits: Vec::new(), retired: Vec::new(), queued: Vec::new(), cpu_waits: Vec::new() };
        Some(Fence { state: std::sync::Arc::new(Mutex::new(st)), device: Mtl(device.clone()), drained: Default::default() })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FenceState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The current event, for a queue Wait. Only to read the fence: `value`.
    pub fn event(&self) -> Retained<ProtocolObject<dyn MTLSharedEvent>> {
        let mut st = self.lock();
        st.handed = true;
        st.event.0.clone()
    }

    /// The fence's value now, its `epoch`, and with `reached` (else 0) the highest value a rewind took back since the last
    /// call with it: D3D12 sets an event when its value is reached, whatever the fence does before the event thread looks.
    pub fn look(&self, reached: bool) -> (u64, u64, u64) {
        let mut st = self.lock();
        let passed = if reached { std::mem::take(&mut st.passed) } else { 0 };
        (st.event.signaledValue(), st.epoch, passed)
    }

    /// The fence's value now.
    pub fn value(&self) -> u64 {
        self.lock().event.signaledValue()
    }

    /// A queue is about to encode a GPU signal of `value` right after its timeline event's signal of `at` (`tl`'s): returns
    /// the event to encode it on. Recorded with the choice of the event, so a rewind in between can't lose the value.
    /// `waited`: a queue Wait is encoded after commit `at` (`GpuSignal::on`).
    pub fn begin_gpu_signal(&self, value: u64, tl: &std::sync::Arc<crate::gpuevent::Timeline>, at: u64, waited: bool) -> Retained<ProtocolObject<dyn MTLSharedEvent>> {
        Self::begin_gpu_signal_state(&self.state, value, tl, at, waited).0
    }

    /// `begin_gpu_signal` for a fence known by its state (a forward's target), and whether the fence is still below
    /// `value`. If not, nothing needs encoding now, but the signal still lands (a rewind may come first).
    pub fn begin_gpu_signal_state(
        state: &crate::gpuevent::FenceTarget,
        value: u64,
        tl: &std::sync::Arc<crate::gpuevent::Timeline>,
        at: u64,
        waited: bool,
    ) -> (Retained<ProtocolObject<dyn MTLSharedEvent>>, bool) {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        let done = st.event.signaledValue();
        let on = waited.then(|| Mtl(st.event.0.clone()));
        if st.retired.is_empty() {
            st.pending.retain(|p| p.value > done || !p.landed());
        } else {
            st.settle();
        }
        let epoch = st.epoch;
        let p = GpuSignal { on, value, tl: tl.clone(), at, epoch, asked: st.asked(value) };
        if !st.retired.is_empty() {
            // Nothing else tells the retired events that a signal of the current one has landed.
            Self::settle_after(state, &p);
        }
        st.pending.push(p);
        let r = (st.event.0.clone(), done < value);
        drop(st);
        gate_wake();
        r
    }

    /// Lands the fence's GPU signals (`FenceState::settle`) once `p` has. The listener holds the state, and with it the
    /// retired events, until then.
    fn settle_after(state: &crate::gpuevent::FenceTarget, p: &GpuSignal) {
        let state = state.clone();
        let f = move || {
            state.lock().unwrap_or_else(|e| e.into_inner()).settle();
            gate_wake();
        };
        match &p.on {
            Some(ev) => listen(ev, p.value, f),
            None => p.tl.notify(p.at, f),
        }
    }

    /// M4DX_WAIT_GATE: what the fence says about a Wait for `value` called on `event` (crate::gate decides).
    pub(crate) fn gate_look(&self, event: &ProtocolObject<dyn MTLSharedEvent>, value: u64) -> crate::gate::Look<Mtl<ProtocolObject<dyn MTLEvent>>> {
        let st = self.lock();
        let reached = event.signaledValue() >= value;
        let replaced = !std::ptr::eq(&*st.event.0, event);
        let encoded = st.encoded(value);
        let gpu = st.gpu.as_ref().filter(|g| crate::gpuevent::on() && !g.multi && !replaced);
        // Not a promise of a higher value (`gpu_wait_event`): it may be a Signal behind this very Wait.
        let promise = gpu.and_then(|g| {
            let &(_, seq) = g.promised.iter().find(|&&(v, _)| v == value)?;
            Some(crate::gate::Promise { owner: g.owner, seq, ev: Mtl(g.ev.0.clone()) })
        });
        crate::gate::Look { reached, replaced, encoded, promise }
    }

    /// Whether GPU work ends a Wait of `queue` for `value` on `event`: a signal that reaches it is encoded, or another queue was
    /// asked for exactly this value. Not a promise of a higher one, nor `queue`'s own: that Signal may stand behind this very Wait.
    pub(crate) fn wait_ends_on_gpu(&self, event: &ProtocolObject<dyn MTLSharedEvent>, value: u64, queue: usize) -> bool {
        let l = self.gate_look(event, value);
        !l.replaced && (l.encoded || l.promise.is_some_and(|p| p.owner != queue))
    }

    /// M4DX_WAIT_GATE: whether `event` is still the fence's event and a queue has already encoded a GPU signal
    /// of at least `value` against it: a GPU wait for `value` then ends when that queue's earlier work does.
    pub fn gpu_promised(&self, event: &ProtocolObject<dyn MTLSharedEvent>, value: u64) -> bool {
        let st = self.lock();
        std::ptr::eq(&*st.event.0, event) && (st.encoded(value) || st.gpu.as_ref().is_some_and(|g| g.promised.iter().any(|&(v, _)| v >= value)))
    }

    /// M4DX_GPU_EVENT: queue `queue` was asked to signal `value` (the Signal call, before its thread encodes it).
    /// Returns the GPU event the encode must signal if the queue owns it (Queue Waits may use it from now on).
    pub fn gpu_promise(&self, value: u64, queue: usize) -> Option<Mtl<ProtocolObject<dyn MTLEvent>>> {
        let mut st = self.lock();
        let r = Self::gpu_event_locked(&mut st, &self.device, value, queue, crate::gate::next_seq());
        drop(st);
        gate_wake();
        r
    }

    /// The fence's GPU event (made with `queue` as its owner if there is none) with `value` recorded as promised,
    /// if `queue` owns it; otherwise the event is marked multi-queue and None. `seq`: `GpuEvent::promised`.
    fn gpu_event_locked(st: &mut FenceState, device: &ProtocolObject<dyn MTLDevice>, value: u64, queue: usize, seq: u64) -> Option<Mtl<ProtocolObject<dyn MTLEvent>>> {
        let done = st.event.signaledValue();
        if st.gpu.is_none() {
            st.gpu = Some(GpuEvent { ev: Mtl(device.newEvent()?), promised: Vec::new(), owner: queue, multi: false });
        }
        let g = st.gpu.as_mut()?;
        if g.owner != queue {
            g.multi = true;
            return None;
        }
        g.promised.retain(|&(v, _)| v > done);
        match g.promised.iter_mut().find(|(v, s)| *v == value && *s != 0) {
            Some(p) if seq == 0 => p.1 = 0,
            _ => g.promised.push((value, seq)),
        }
        Some(Mtl(g.ev.0.clone()))
    }

    /// M4DX_GPU_EVENT: the GPU events queue `queue` signals `value` on when it encodes the Signal: `promised` (from
    /// `gpu_promise` at the call) and the fence's current GPU event if the queue owns it and it is another one (a
    /// CPU Signal replaced it since). Empty: the Signal only forwards.
    pub fn gpu_signal_events(&self, value: u64, promised: Option<Mtl<ProtocolObject<dyn MTLEvent>>>, queue: usize) -> Vec<Mtl<ProtocolObject<dyn MTLEvent>>> {
        let mut st = self.lock();
        let cur = Self::gpu_event_locked(&mut st, &self.device, value, queue, 0);
        drop(st);
        gate_wake();
        if !crate::gpuevent::waits() {
            return Vec::new();
        }
        let mut v: Vec<Mtl<ProtocolObject<dyn MTLEvent>>> = promised.into_iter().collect();
        if let Some(c) = cur {
            if !v.iter().any(|p| std::ptr::eq(&*p.0, &*c.0)) {
                v.push(c);
            }
        }
        v
    }

    /// M4DX_GPU_EVENT_WAITS=1: the GPU event to wait on for `value` instead of `event` (the fence's shared event when
    /// the Wait was called): Some when `event` is still current and hasn't reached the value, and the owner of the
    /// GPU event (the only queue that signalled the fence since the last CPU Signal) was asked to signal exactly
    /// the value. None: wait on `event` (reached, or the CPU, another queue or a forward gets it there).
    /// A promise of a higher value isn't enough: the CPU or another queue, not asked yet, may bring the fence to `value`
    /// first, and only on the shared event, while the owner's Signal is behind work that needs this very Wait to end
    /// (Q: Wait 2, Signal 3; P: Wait 1, Signal 2; then the CPU signals 1). The queues then stood still until Metal
    /// dropped the Wait after ~4 s, and P's work ran without it (queue_fuzz.rs, research/queue_stall.md).
    /// Not when `queue` (the waiting queue) owns the GPU event: its promises may be Signals queued after this Wait
    /// (M4DX_WAIT_GATE encodes a Wait after Signals called later on the app's thread have promised), which the queue
    /// can only reach past the Wait (vkd3d test_fence_ping_pong_deadlock_stress deadlocked on its own GPU event).
    pub fn gpu_wait_event(&self, event: &ProtocolObject<dyn MTLSharedEvent>, value: u64, queue: usize) -> Option<Mtl<ProtocolObject<dyn MTLEvent>>> {
        if !crate::gpuevent::waits() {
            return None;
        }
        let st = self.lock();
        if !std::ptr::eq(&*st.event.0, event) || st.event.signaledValue() >= value {
            return None;
        }
        let g = st.gpu.as_ref()?;
        (!g.multi && g.owner != queue && g.promised.iter().any(|&(v, _)| v == value)).then(|| Mtl(g.ev.0.clone()))
    }

    /// M4DX_GPU_EVENT: a queue Wait for `value` was encoded on the shared event `event`.
    pub fn note_shared_wait(&self, event: &ProtocolObject<dyn MTLSharedEvent>, value: u64) {
        let mut st = self.lock();
        if std::ptr::eq(&*st.event.0, event) && st.event.signaledValue() < value {
            st.gpu_waits.push(value);
            st.queue_waited = true;
        }
    }

    /// M4DX_GPU_EVENT: whether a queue Signal should also signal the shared event on the GPU (as without the flag):
    /// queues wait on this fence (a forward would put a CPU round trip between them), or more than one queue signals the fence.
    pub fn shared_signal_wanted(&self) -> bool {
        let mut st = self.lock();
        let done = st.event.signaledValue();
        st.gpu_waits.retain(|&v| v > done);
        st.queue_waited && !crate::gpuevent::waits() || !st.gpu_waits.is_empty() || st.gpu.as_ref().is_some_and(|g| g.multi)
    }

    /// M4DX_GPU_EVENT: a queue will forward `value` into the shared event (`forward_landed`).
    pub fn forward_target(&self, value: u64) -> crate::gpuevent::FenceTarget {
        let mut st = self.lock();
        let asked = st.asked(value);
        st.fwd.push((value, asked));
        drop(st);
        self.state.clone()
    }

    /// M4DX_GPU_EVENT: the queue's timeline passed the commit a GPU Signal of `value` followed: the fence has
    /// the value now, as a GPU signal of the shared event would have set it (also after a rewind). `late`: a GPU signal
    /// that took the forward over landed before (`Timeline::take_unsignalled_forwards`), and only that one counts
    /// (`FenceState::pending`).
    pub fn forward_landed(state: &crate::gpuevent::FenceTarget, value: u64, late: bool) {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = st.fwd.iter().position(|&(v, _)| v == value) {
            st.fwd.remove(i); // the oldest of that value
        }
        if !late {
            raise(&st.event, value);
            st.raise_retired(value);
        }
        st.let_go();
        let done = st.event.signaledValue();
        if let Some(g) = st.gpu.as_mut() {
            g.promised.retain(|&(v, _)| v > done);
        }
        drop(st);
        gate_wake();
    }

    /// FENCE_NOTIFY: wake the fence-event thread when the fence reaches `value`.
    pub fn notify(&self, value: u64) {
        let mut st = self.lock();
        let done = st.event.signaledValue();
        if done >= value {
            drop(st);
            wake_waiter();
            return;
        }
        st.watches.retain(|&v| v > done);
        st.watches.push(value);
        // Registered under the lock, so a rewind either sees this watch or runs after it is on `event`.
        // The block only takes WAKE_SEQ, never the fence lock.
        watch(&st.event, value);
    }

    /// The app released its last public reference to the fence (QUEUE_WAIT with queue 0, from the PE side's
    /// Fence::Release). D3D12 lets every waiter go then (vkd3d-proton test_fence_wait_robustness: a queue Wait for a
    /// value nobody signals ends). But a Wait for a value a queue Signal already issued will reach must still come
    /// after the work that Signal follows: setting u64::MAX at once let such Waits through early, so the other queue's
    /// work ran before what it depended on (asynccomputetest: a DIRECT queue reading a COMPUTE queue's output). So the
    /// fence goes to u64::MAX once the GPU signals issued on it so far have landed, or after RELEASE_TIMEOUT if they
    /// don't (a pending Signal behind a Wait only the release can end).
    pub fn release_waiters(&self) {
        crate::stats::count(crate::stats::FENCE_RELEASES, 1);
        let mut st = self.lock();
        st.handed = true; // the listener below stays on this event
        let done = st.event.signaledValue();
        let last = st.pending.iter().map(|p| &p.value).chain(st.fwd.iter().map(|(v, _)| v)).chain(st.queued.iter().map(|(v, _)| v)).chain(st.gpu.iter().flat_map(|g| g.promised.iter().map(|(v, _)| v))).copied().filter(|&v| v > done).max();
        let Some(last) = last.filter(|&v| v != u64::MAX) else {
            drop(st);
            self.cpu_signal(u64::MAX);
            return;
        };
        crate::stats::count(crate::stats::FENCE_RELEASE_DEFERRED, 1);
        // The listener's block holds the state (and so the events) until it has run.
        let state = self.state.clone();
        let block = block2::RcBlock::new(move |_ev: std::ptr::NonNull<ProtocolObject<dyn MTLSharedEvent>>, _value: u64| Self::release_landed(&state));
        unsafe { st.event.notifyListener_atValue_block(&fence_listener().0, last, block2::RcBlock::as_ptr(&block)) };
        drop(st);
        let weak = std::sync::Arc::downgrade(&self.state);
        let when = dispatch2::DispatchTime::try_from(RELEASE_TIMEOUT).unwrap_or(dispatch2::DispatchTime::NOW);
        let q = dispatch2::DispatchQueue::global_queue(dispatch2::GlobalQueueIdentifier::QualityOfService(dispatch2::DispatchQoS::Utility));
        let _ = q.after(when, move || {
            let Some(state) = weak.upgrade() else { return };
            if state.lock().unwrap_or_else(|e| e.into_inner()).event.signaledValue() != u64::MAX {
                static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4 {
                    eprintln!("m4dx: a released fence's pending GPU signals didn't land within {} ms; its waiters are let go now", RELEASE_TIMEOUT.as_millis());
                }
                Self::release_landed(&state);
            }
        });
    }

    /// A queue Signal of `value` was queued for the queue's thread (`dequeued` once encoded).
    pub fn queued(&self, value: u64) {
        let mut st = self.lock();
        let epoch = st.epoch;
        st.queued.push((value, epoch));
    }

    /// Whether a queue was asked to signal at least `value` and its thread hasn't encoded that yet.
    pub(crate) fn signal_called(&self, value: u64) -> bool {
        self.lock().queued.iter().any(|&(v, _)| v >= value)
    }

    pub fn dequeued(&self, value: u64) {
        let mut st = self.lock();
        // The newest of that value: the one of `asked`, the oldest, stays until the last of them is encoded.
        if let Some(i) = st.queued.iter().rposition(|&(v, _)| v == value) {
            st.queued.remove(i);
        }
        st.let_go();
        drop(st);
        gate_wake();
    }

    /// `release_waiters`' u64::MAX, on the event the fence has now.
    fn release_landed(state: &crate::gpuevent::FenceTarget) {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        st.gpu = None;
        st.event.setSignaledValue(u64::MAX);
        st.raise_retired(u64::MAX);
        drop(st);
        gate_wake();
    }

    /// ID3D12Fence::Signal from the CPU. A lower value (a rewind) can't be set on an MTLSharedEvent, so a fresh event
    /// takes over at that value. GPU signals still pending on the old event set the fence when they land (a GPU signal
    /// sets the fence's value, also after a rewind: vkd3d-proton test_fence_pending_signal_cpu_rewind), which their
    /// queues' timelines tell (`GpuSignal`). GPU Waits stay encoded on the old event: it gets every value the fence takes
    /// from now on, and u64::MAX once the last Signal called before the rewind has landed, so none can hang. Not as in
    /// D3D12: with no such Signal under way, a Wait still open goes at the rewind.
    pub fn cpu_signal(&self, value: u64) {
        self.cpu_signal_inner(value);
        gate_wake();
    }

    /// Blocks until the fence has reached `value` (a rewind right after it counts too, as in D3D12) or `ms` pass; whether it did.
    pub fn cpu_wait(&self, value: u64, ms: u64) -> bool {
        static ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut e = {
            let mut st = self.lock();
            if st.event.signaledValue() >= value {
                return true;
            }
            st.cpu_waits.push((id, value, false));
            st.event.0.clone()
        };
        loop {
            let woken = e.waitUntilSignaledValue_timeoutMS(value, ms);
            let mut st = self.lock();
            let Some(i) = st.cpu_waits.iter().position(|w| w.0 == id) else { return false };
            let reached = st.cpu_waits[i].2 || st.event.signaledValue() >= value;
            // A rewind during the wait swaps the event (and releases the old one): wait again on the new one.
            if reached || !woken || std::ptr::eq(&*e, &*st.event.0) {
                st.cpu_waits.swap_remove(i);
                return reached;
            }
            e = st.event.0.clone();
        }
    }

    fn cpu_signal_inner(&self, value: u64) {
        let mut st = self.lock();
        st.settle();
        // M4DX_GPU_EVENT: the CPU can't signal the GPU event, so new Waits must not count on it; the owner's
        // Signals already asked for still signal it (they hold it), for the Waits encoded on it.
        st.gpu = None;
        st.raise_retired(value);
        let had = st.event.signaledValue();
        if value >= had {
            st.event.setSignaledValue(value);
            return;
        }
        let Some(fresh) = crate::evcount::shared_event(&self.device) else { return };
        for w in st.cpu_waits.iter_mut().filter(|w| w.1 <= had) {
            w.2 = true;
        }
        fresh.setSignaledValue(value);
        let old = std::mem::replace(&mut st.event, Mtl(fresh));
        st.passed = st.passed.max(had);
        let epoch = st.epoch;
        st.epoch += 1;
        st.gpu_waits.clear();
        let done = old.signaledValue();
        // Waiter wakes still pending move to the fresh event (all are above `done`, so above the
        // rewound value too). Their old registrations fire early, at u64::MAX: a spurious wake only.
        st.watches.retain(|&v| v > done);
        for &v in &st.watches {
            watch(&st.event, v);
        }
        for p in st.pending.iter().filter(|p| p.epoch == epoch) {
            Self::settle_after(&self.state, p);
        }
        // Kept only if a Wait may be on it, or a signal is known to have landed from this event alone. An app that rewinds a fence over and over
        // while Signals are queued left thousands behind, and every later signal went through all of them.
        let needed = std::mem::take(&mut st.handed) || st.pending.iter().any(|p| p.on.is_some() && p.epoch == epoch);
        if needed && (!st.pending.is_empty() || !st.fwd.is_empty() || !st.queued.is_empty()) {
            st.retired.push(Retired { ev: old, epoch });
        } else {
            old.setSignaledValue(u64::MAX);
        }
    }
}

/// Committed buffer. The D3D12 GPU virtual address is the Metal `gpuAddress`.
pub struct Buffer {
    pub device: std::sync::Arc<Device>,
    pub mtl: Mtl<ProtocolObject<dyn MTLBuffer>>,
    pub gpu_va: u64,
    pub cpu_ptr: u64,
    pub heap: Option<std::sync::Arc<Heap>>,
    /// A no-copy buffer over a host heap: resident on its own.
    pub host: bool,
}

impl Buffer {
    pub fn create(device: &std::sync::Arc<Device>, size: u64, kind: u32) -> Option<Buffer> {
        let buf = device.mtl.newBufferWithLength_options(size.max(1) as usize, storage_options(kind) | MTLResourceOptions::HazardTrackingModeUntracked)?;
        device.add_resident(ProtocolObject::from_ref(&*buf));
        crate::faultlog::rec(Ev::BufNew, buf.gpuAddress(), buf.length() as u64, kind as u64);
        Some(Buffer::wrap(device, buf, kind, None))
    }

    /// A committed ID3D12Resource buffer: alone in its own heap, so its GPU address is 64 KiB
    /// aligned like D3D12's (see Heap::pad). D3D12 rounds committed buffers to 64 KiB anyway.
    pub fn create_committed(device: &std::sync::Arc<Device>, size: u64, kind: u32) -> Option<Buffer> {
        let heap = std::sync::Arc::new(Heap::create(device, size.max(1), kind)?);
        Buffer::create_placed(&heap, size.max(1), 0)
    }

    pub fn create_placed(heap: &std::sync::Arc<Heap>, size: u64, offset: u64) -> Option<Buffer> {
        let opts = storage_options(heap.kind) | MTLResourceOptions::HazardTrackingModeUntracked;
        if offset.checked_add(size)? > heap.size {
            return None;
        }
        let Some(mtl) = &heap.mtl else {
            // Host heap: a no-copy buffer over [host + offset, + size), whole pages where the heap has them.
            if offset % HOST_PAGE != 0 {
                return None;
            }
            let len = size.max(1).next_multiple_of(HOST_PAGE).min(heap.size - offset);
            let ptr = std::ptr::NonNull::new((heap.host + offset) as *mut std::ffi::c_void)?;
            let buf = unsafe { heap.device.mtl.newBufferWithBytesNoCopy_length_options_deallocator(ptr, len as usize, MTLResourceOptions::StorageModeShared | MTLResourceOptions::HazardTrackingModeUntracked, None) }?;
            heap.device.add_resident(ProtocolObject::from_ref(&*buf));
            crate::faultlog::rec(Ev::BufNew, buf.gpuAddress(), buf.length() as u64, wire::M4DX_HEAP_READBACK as u64);
            let mut b = Buffer::wrap(&heap.device, buf, wire::M4DX_HEAP_READBACK, Some(heap.clone()));
            b.host = true;
            return Some(b);
        };
        let buf = unsafe { mtl.newBufferWithLength_options_offset(size.max(1) as usize, opts, (offset + heap.pad) as usize) }?;
        heap.occupy(&*buf as *const _ as *const u8 as usize, offset, size.max(1));
        Some(Buffer::wrap(&heap.device, buf, heap.kind, Some(heap.clone())))
    }

    fn wrap(device: &std::sync::Arc<Device>, buf: Retained<ProtocolObject<dyn MTLBuffer>>, kind: u32, heap: Option<std::sync::Arc<Heap>>) -> Buffer {
        let gpu_va = buf.gpuAddress();
        let cpu_ptr = if kind == wire::M4DX_HEAP_DEFAULT { 0 } else { buf.contents().as_ptr() as u64 };
        Buffer { device: device.clone(), mtl: Mtl(buf), gpu_va, cpu_ptr, heap, host: false }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        if let Some(h) = self.heap.as_ref().filter(|_| !self.host) {
            h.vacate(&*self.mtl.0 as *const _ as *const u8 as usize);
        }
        if self.heap.is_none() || self.host {
            self.device.remove_resident(ProtocolObject::from_ref(&*self.mtl.0));
            crate::faultlog::rec(Ev::BufFree, self.gpu_va, self.mtl.length() as u64, 0);
        }
    }
}

/// A texture view (SRV/UAV with another format or a mip/array subrange).
pub struct View {
    pub texture: std::sync::Arc<Texture>,
    pub mtl: Mtl<ProtocolObject<dyn MTLTexture>>,
}

impl View {
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        tex: &std::sync::Arc<Texture>, dxgi_format: u32, first_mip: u32, mip_count: u32, first_slice: u32, slice_count: u32, view_type: u32, swizzle: u32,
    ) -> Option<View> {
        View::create_on(tex, &tex.mtl, dxgi_format, first_mip, mip_count, first_slice, slice_count, view_type, swizzle)
    }

    /// `create` on `src`: the texture itself, or its M4DX_RT_COMPRESS twin (same shape) for a UAV.
    #[allow(clippy::too_many_arguments)]
    pub fn create_on(
        tex: &std::sync::Arc<Texture>, src: &ProtocolObject<dyn MTLTexture>, dxgi_format: u32, first_mip: u32, mip_count: u32, first_slice: u32, slice_count: u32,
        view_type: u32, swizzle: u32,
    ) -> Option<View> {
        let fmt = crate::formats::view_format(src.pixelFormat(), dxgi_format)?;
        if crate::formats::block_encoding(fmt) != crate::formats::block_encoding(src.pixelFormat()) {
            // Metal would end the process ("not compatible with texture view pixelFormat"); the app gets a null descriptor instead.
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if n <= 8 || n.is_power_of_two() {
                eprintln!("m4dx: refused a {fmt:?} view of a {:?} texture (#{n}, {}x{}; not valid D3D12)", src.pixelFormat(), src.width(), src.height());
            }
            return None;
        }
        let layers = src.arrayLength() as u32 * if matches!(tex.ty, MTLTextureType::TypeCube | MTLTextureType::TypeCubeArray) { 6 } else { 1 };
        if first_mip >= tex.mips || first_slice >= layers.max(1) {
            return None;
        }
        let mips = if mip_count == 0 { tex.mips - first_mip } else { mip_count.min(tex.mips - first_mip) };
        let slices = if slice_count == 0 { layers - first_slice } else { slice_count.min(layers - first_slice) };
        let ty = view_mtl_type(view_type).unwrap_or(tex.ty);
        reinterpret_check(src, fmt);
        let levels = objc2_foundation::NSRange::new(first_mip as usize, mips.max(1) as usize);
        let layers = objc2_foundation::NSRange::new(first_slice as usize, slices.max(1) as usize);
        if let Some(sw) = view_swizzle(dxgi_format, swizzle) {
            if let Some(v) = unsafe { src.newTextureViewWithPixelFormat_textureType_levels_slices_swizzle(fmt, ty, levels, layers, sw) } {
                return Some(View { texture: tex.clone(), mtl: Mtl(v) });
            }
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| eprintln!("m4dx: texture view swizzle unsupported for {fmt:?} (ignored)"));
        }
        let v = unsafe { src.newTextureViewWithPixelFormat_textureType_levels_slices(fmt, ty, levels, layers) }?;
        Some(View { texture: tex.clone(), mtl: Mtl(v) })
    }
}

/// M4DX_TEX_USAGE_NARROW: a view in `fmt` of a texture created without PixelFormatView must only
/// change sRGB encoding. D3D12 allows nothing else on the resources that lack the flag
/// (formats::needs_format_view drops it only where no allowed view reinterprets); an app that does
/// it anyway gets the view (as Metal creates it, the data may read wrong if the texture is
/// compressed) and one log line.
pub fn reinterpret_check(t: &ProtocolObject<dyn MTLTexture>, fmt: MTLPixelFormat) {
    if t.usage().contains(MTLTextureUsage::PixelFormatView) || crate::formats::srgb_only(t.pixelFormat(), fmt) {
        return;
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    let base = t.pixelFormat();
    ONCE.call_once(|| eprintln!("m4dx: view in {fmt:?} of a fully typed {base:?} texture without PixelFormatView (M4DX_TEX_USAGE_NARROW; not valid D3D12)"));
}

/// The Metal swizzle of an SRV's D3D12 Shader4ComponentMapping (0 = the default mapping), or None
/// for the identity. Each component takes 3 bits: 0-3 a memory component, 4 zero, 5 one. The
/// stencil planes (X24_TYPELESS_G8_UINT, X32_TYPELESS_G8X24_UINT) hold stencil in D3D12's G, but
/// Metal's X32_Stencil8 views return it in red, so they always need one.
pub fn view_swizzle(dxgi_format: u32, mapping: u32) -> Option<MTLTextureSwizzleChannels> {
    const DEFAULT: u32 = 0x1688;
    let mapping = if mapping == 0 { DEFAULT } else { mapping };
    let stencil = matches!(dxgi_format, 22 | 47);
    if mapping == DEFAULT && !stencil {
        return None;
    }
    let channel = |c: u32| -> MTLTextureSwizzle {
        match ((mapping >> (3 * c)) & 7, stencil) {
            (0, false) => MTLTextureSwizzle::Red,
            (1, false) => MTLTextureSwizzle::Green,
            (2, false) => MTLTextureSwizzle::Blue,
            (3, false) => MTLTextureSwizzle::Alpha,
            (1, true) => MTLTextureSwizzle::Red,
            (3, true) | (5, _) => MTLTextureSwizzle::One,
            _ => MTLTextureSwizzle::Zero,
        }
    };
    Some(MTLTextureSwizzleChannels { red: channel(0), green: channel(1), blue: channel(2), alpha: channel(3) })
}

/// An MTLSamplerState created for argument buffers (D3D12 sampler descriptor).
pub struct Sampler {
    pub mtl: Mtl<ProtocolObject<dyn MTLSamplerState>>,
}

impl Sampler {
    pub fn create(device: &Device, p: &wire::m4dx_sampler_create_params) -> Option<Sampler> {
        let d = MTLSamplerDescriptor::new();
        // D3D12_FILTER: bit 0 mip linear, bit 2 mag linear, bit 4 min linear, 0x40 anisotropic, and the
        // reduction type in bits 7-8: 0 standard, 1 comparison, 2 minimum, 3 maximum.
        let f = p.filter;
        let reduction = (f >> 7) & 3;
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
        let border = border_color(reduction == 1, b);
        d.setBorderColor(border);
        if [p.address_u, p.address_v, p.address_w].contains(&4) && !border_is_exact(reduction == 1, b) {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| eprintln!("m4dx: sampler border {b:?} (filter 0x{f:x}, comparison {}) becomes {border:?}", p.comparison_func));
        }
        d.setLodMinClamp(p.min_lod.max(0.0));
        d.setLodMaxClamp(if p.max_lod.is_finite() { p.max_lod } else { f32::MAX });
        match reduction {
            1 => d.setCompareFunction(crate::pipeline::compare(p.comparison_func)),
            // Min/max filtering (depth pyramids, for example). Metal applies it only with linear min, mag and
            // mip filters. M4DX_SAMPLER_REDUCTION=0 filters them as standard samplers (A/B).
            2 | 3 if reduction_enabled() => {
                d.setReductionMode(if reduction == 2 { MTLSamplerReductionMode::Minimum } else { MTLSamplerReductionMode::Maximum });
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| eprintln!("m4dx: min/max reduction sampler (filter 0x{f:x})"));
            }
            _ => {}
        }
        d.setSupportArgumentBuffers(true);
        let s = device.mtl.newSamplerStateWithDescriptor(&d)?;
        Some(Sampler { mtl: Mtl(s) })
    }
}

/// The nearest of Metal's three border colours. A comparison sampler compares with the border's red only, so its alpha
/// must not choose: {1, 1, 1, 0} is 1 there.
fn border_color(comparison: bool, b: [f32; 4]) -> MTLSamplerBorderColor {
    if b[3] == 0.0 && !comparison {
        MTLSamplerBorderColor::TransparentBlack
    } else if b[0] >= 0.5 {
        MTLSamplerBorderColor::OpaqueWhite
    } else {
        MTLSamplerBorderColor::OpaqueBlack
    }
}

fn border_is_exact(comparison: bool, b: [f32; 4]) -> bool {
    if comparison { b[0] == 0.0 || b[0] == 1.0 } else { [[0.0; 4], [0.0, 0.0, 0.0, 1.0], [1.0; 4]].contains(&b) }
}

fn reduction_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("M4DX_SAMPLER_REDUCTION").map(|v| v != "0").unwrap_or(true))
}

pub fn view_mtl_type(view_type: u32) -> Option<MTLTextureType> {
    Some(match view_type {
        // D3D12 1D textures are height-1 2D textures (TexShape::descriptor).
        wire::M4DX_VIEW_1D if crate::dxilconv::tex1d_as_2d() => MTLTextureType::Type2D,
        wire::M4DX_VIEW_1D_ARRAY if crate::dxilconv::tex1d_as_2d() => MTLTextureType::Type2DArray,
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

/// A texture-buffer view of a buffer range (typed buffer views, UAV counters).
pub struct BufferView {
    pub mtl: Mtl<ProtocolObject<dyn MTLTexture>>,
    /// Dropped after `mtl`: the memory under the view counts as free once the last reference is gone.
    pub buffer: std::sync::Arc<Buffer>,
}

impl BufferView {
    /// Returns the view and the padding (in elements) between its start and `offset`.
    pub fn create(buffer: &std::sync::Arc<Buffer>, offset: u64, elements: u32, dxgi_format: u32, writable: bool) -> Option<(BufferView, u32)> {
        let fmt = mtl_format(dxgi_format)?;
        let elem = crate::formats::bytes_per_element(fmt)? as u64;
        // Metal needs aligned views: align down and report the padding (MSC applies it to UAV counters;
        // for typed views it doesn't, see buffer_descriptor on the PE side).
        let align = (buffer.device.mtl.minimumTextureBufferAlignmentForPixelFormat(fmt) as u64).max(1);
        let aligned = offset / align * align;
        let pad = offset - aligned;
        if crate::env_flags::trace() {
            eprintln!("m4dx: buffer view fmt {fmt:?} offset {offset} align {align} -> view at {aligned}, pad {pad} bytes, {elements} elements");
        }
        if pad % elem != 0 {
            return None;
        }
        let pad_elems = (pad / elem) as u32;
        let width = elements as u64 + pad_elems as u64;
        if aligned + width * elem > buffer.mtl.length() as u64 {
            return None;
        }
        let mut usage = MTLTextureUsage::ShaderRead | MTLTextureUsage::PixelFormatView;
        if writable {
            usage |= MTLTextureUsage::ShaderWrite;
            if matches!(fmt, MTLPixelFormat::R32Uint | MTLPixelFormat::R32Sint) {
                usage |= MTLTextureUsage::ShaderAtomic; // InterlockedAdd on typed R32 UAVs and counters
            }
        }
        let d = unsafe {
            MTLTextureDescriptor::textureBufferDescriptorWithPixelFormat_width_resourceOptions_usage(fmt, width as usize, buffer.mtl.resourceOptions(), usage)
        };
        let t = buffer.mtl.newTextureWithDescriptor_offset_bytesPerRow(&d, aligned as usize, (width * elem) as usize)?;
        Some((BufferView { buffer: buffer.clone(), mtl: Mtl(t) }, pad_elems))
    }
}

/// Debug (M4DX_DUMP_TEXTURES): every texture created, so the capture hook can dump them.
pub static LIVE_TEXTURES: std::sync::Mutex<Vec<std::sync::Weak<Texture>>> = std::sync::Mutex::new(Vec::new());

fn half_to_f32(h: u16) -> f32 {
    let (s, e, m) = ((h >> 15) as u32, ((h >> 10) & 31) as u32, (h & 1023) as u32);
    let v = if e == 0 { m as f32 / 1024.0 / 16384.0 } else if e == 31 { f32::INFINITY } else { (1.0 + m as f32 / 1024.0) * 2f32.powi(e as i32 - 15) };
    if s != 0 { -v } else { v }
}

fn small_float(bits: u32, mbits: u32) -> f32 {
    let (e, m) = (bits >> mbits, bits & ((1 << mbits) - 1));
    if e == 0 { m as f32 / (1 << mbits) as f32 * 2f32.powi(-14) } else { (1.0 + m as f32 / (1 << mbits) as f32) * 2f32.powi(e as i32 - 15) }
}

fn r11g11b10(p: u32) -> [f32; 3] {
    [small_float(p & 0x7ff, 6), small_float((p >> 11) & 0x7ff, 6), small_float(p >> 22, 5)]
}

/// Writes every live 2D texture of size w x h (mip 0, slice 0) to `dir` as BMP, for formats it can decode.
pub fn debug_dump_textures(dir: &str, w: u32, h: u32) {
    let live: Vec<_> = LIVE_TEXTURES.lock().unwrap().iter().filter_map(|t| t.upgrade()).collect();
    let to8 = |v: f32| (v.max(0.0).min(1.0).powf(1.0 / 2.2) * 255.0 + 0.5) as u8;
    for (i, t) in live.iter().enumerate() {
        if t.width != w || t.height != h || t.ty != MTLTextureType::Type2D {
            continue;
        }
        let f = t.mtl.pixelFormat();
        let bpp = match f {
            MTLPixelFormat::RGBA16Float => 8,
            MTLPixelFormat::RGBA8Unorm | MTLPixelFormat::RGBA8Unorm_sRGB | MTLPixelFormat::BGRA8Unorm | MTLPixelFormat::BGRA8Unorm_sRGB
            | MTLPixelFormat::RG11B10Float | MTLPixelFormat::RGB10A2Unorm | MTLPixelFormat::R32Uint | MTLPixelFormat::R32Float
            | MTLPixelFormat::RG16Float => 4,
            MTLPixelFormat::R16Float => 2,
            MTLPixelFormat::R8Unorm => 1,
            _ => continue,
        };
        let (wu, hu) = (w as usize, h as usize);
        let size = MTLSize { width: wu, height: hu, depth: 1 };
        let Some(raw) = t.device.debug_read_region(t, 0, 0, MTLOrigin { x: 0, y: 0, z: 0 }, size, wu * bpp, hu) else { continue };
        let mut px = Vec::with_capacity(wu * hu * 4);
        for p in raw.chunks_exact(bpp) {
            let u32le = |o: usize| u32::from_le_bytes([p[o], p[o + 1], p[o + 2], p[o + 3]]);
            let h16 = |o: usize| half_to_f32(u16::from_le_bytes([p[o], p[o + 1]]));
            let rgba: [u8; 4] = match f {
                MTLPixelFormat::RGBA8Unorm | MTLPixelFormat::RGBA8Unorm_sRGB => [p[0], p[1], p[2], 255],
                MTLPixelFormat::BGRA8Unorm | MTLPixelFormat::BGRA8Unorm_sRGB => [p[2], p[1], p[0], 255],
                MTLPixelFormat::RG11B10Float | MTLPixelFormat::R32Uint => {
                    let c = r11g11b10(u32le(0));
                    [to8(c[0]), to8(c[1]), to8(c[2]), 255]
                }
                MTLPixelFormat::RGB10A2Unorm => {
                    let v = u32le(0);
                    [((v & 1023) >> 2) as u8, (((v >> 10) & 1023) >> 2) as u8, (((v >> 20) & 1023) >> 2) as u8, 255]
                }
                MTLPixelFormat::RGBA16Float => [to8(h16(0)), to8(h16(2)), to8(h16(4)), 255],
                MTLPixelFormat::RG16Float => [to8(h16(0).abs() * 8.0), to8(h16(2).abs() * 8.0), 0, 255],
                MTLPixelFormat::R32Float => {
                    let g = to8(f32::from_bits(u32le(0)));
                    [g, g, g, 255]
                }
                MTLPixelFormat::R16Float => {
                    let g = to8(h16(0));
                    [g, g, g, 255]
                }
                _ => [p[0], p[0], p[0], 255],
            };
            px.extend_from_slice(&rgba);
        }
        let path = format!("{dir}/tex{i:03}_dxgi{}.bmp", t.dxgi_format);
        match write_bmp(&path, w, h, &px) {
            Ok(()) => eprintln!("m4dx: dumped {path}"),
            Err(e) => eprintln!("m4dx: dump {path}: {e}"),
        }
    }
}

/// Converts raw texels of a colour format to 8-bit RGBA for debug images. Formats without a
/// decoder are passed through as 4-byte texels.
pub fn rgba8_from(f: MTLPixelFormat, raw: &[u8]) -> Vec<u8> {
    let to8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    let srgb8 = |v: f32| to8(if v <= 0.0031308 { v * 12.92 } else { 1.055 * v.max(0.0).powf(1.0 / 2.4) - 0.055 });
    match f {
        MTLPixelFormat::BGRA8Unorm | MTLPixelFormat::BGRA8Unorm_sRGB => raw.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0], p[3]]).collect(),
        MTLPixelFormat::RGB10A2Unorm | MTLPixelFormat::BGR10A2Unorm => raw
            .chunks_exact(4)
            .flat_map(|p| {
                let v = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
                let c = |i: u32| ((v >> (10 * i)) & 1023) as f32 / 1023.0;
                let (r, g, b) = if f == MTLPixelFormat::BGR10A2Unorm { (c(2), c(1), c(0)) } else { (c(0), c(1), c(2)) };
                [to8(r), to8(g), to8(b), ((v >> 30) * 85) as u8]
            })
            .collect(),
        MTLPixelFormat::RGBA16Float => raw
            .chunks_exact(8)
            .flat_map(|p| {
                let h = |o: usize| half_to_f32(u16::from_le_bytes([p[o], p[o + 1]]));
                [srgb8(h(0)), srgb8(h(2)), srgb8(h(4)), to8(h(6))]
            })
            .collect(),
        _ => raw.to_vec(),
    }
}

#[cfg(test)]
mod fence_tests {
    //! The fence's bookkeeping, with timelines the test moves itself: no GPU work.
    use super::*;
    use crate::gpuevent::Timeline;
    use std::sync::Arc;

    struct Queue {
        ev: Retained<ProtocolObject<dyn MTLSharedEvent>>,
        tl: Arc<Timeline>,
    }

    fn mtl() -> Retained<ProtocolObject<dyn MTLDevice>> {
        MTLCreateSystemDefaultDevice().expect("Metal device")
    }

    fn queue(d: &Retained<ProtocolObject<dyn MTLDevice>>) -> Queue {
        let ev = d.newSharedEvent().unwrap();
        Queue { tl: Timeline::new(&ev), ev }
    }

    fn until(what: &str, f: impl Fn() -> bool) {
        let t = std::time::Instant::now();
        while !f() {
            assert!(t.elapsed() < std::time::Duration::from_secs(5), "never: {what}");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// Long enough for a listener that shouldn't have fired to run.
    fn quiet() {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    /// Two Signals of one queue after the same commit, on two fences: the second must not be visible while the feedback
    /// handler is still landing the first.
    #[test]
    fn a_signal_doesnt_overtake_a_forward_being_landed() {
        let d = mtl();
        let (a, b, c, q) = (Fence::with_mtl(&d, 0).unwrap(), Fence::with_mtl(&d, 0).unwrap(), Fence::with_mtl(&d, 0).unwrap(), queue(&d));
        q.tl.forward(1, a.forward_target(1), 1);
        q.tl.forward(2, c.forward_target(1), 1);
        let (tb, held) = (b.forward_target(1), a.lock());
        std::thread::scope(|s| {
            let h = s.spawn(|| q.tl.complete(1)); // blocks on fence a's lock
            until("commit 1 is done", || q.tl.value() == 1);
            quiet();
            q.tl.forward(1, tb, 1);
            let early_b = b.event().signaledValue();
            // Another commit's report meanwhile.
            q.tl.complete(2);
            let early_c = c.event().signaledValue();
            drop(held);
            h.join().unwrap();
            assert_eq!((early_b, early_c), (0, 0), "later Signals were visible before the first");
        });
        assert_eq!((a.event().signaledValue(), b.event().signaledValue(), c.event().signaledValue()), (1, 1, 1));
        assert!(q.tl.wait(2, 0));
    }

    /// SetEventOnCompletion(10, NULL) on one thread; another signals 10 and at once 0. The value was reached.
    #[test]
    fn a_cpu_wait_ends_when_its_value_was_reached_before_a_rewind() {
        let d = mtl();
        for _ in 0..50 {
            let f = Fence::with_mtl(&d, 0).unwrap();
            std::thread::scope(|s| {
                let h = s.spawn(|| f.cpu_wait(10, 1000));
                until("the wait is registered", || f.lock().cpu_waits.len() == 1);
                f.cpu_signal(10);
                f.cpu_signal(0);
                assert!(h.join().unwrap(), "the wait missed the value");
            });
            assert!(f.lock().cpu_waits.is_empty());
        }
        // A rewind that didn't reach the value ends nothing.
        let f = Fence::with_mtl(&d, 5).unwrap();
        std::thread::scope(|s| {
            let h = s.spawn(|| f.cpu_wait(10, 1000));
            until("the wait is registered", || f.lock().cpu_waits.len() == 1);
            f.cpu_signal(1);
            assert!(!h.join().unwrap());
        });
    }

    #[test]
    fn cpu_signal_releases_waits_on_a_replaced_event() {
        let d = mtl();
        let (f, q) = (Fence::with_mtl(&d, 0).unwrap(), queue(&d));
        let old = f.begin_gpu_signal(20, &q.tl, 1, false);
        f.event(); // a Wait is called on it
        f.cpu_signal(5);
        f.cpu_signal(1);
        assert!(old.signaledValue() == 5 && f.event().signaledValue() == 1);
        // A queue Wait for 10 is encoded on `old`.
        f.cpu_signal(10);
        assert_eq!(old.signaledValue(), 10);
        // Up to and past the pending signal's own value, then rewound: the GPU hasn't signalled 20 yet.
        f.cpu_signal(30);
        assert_eq!(old.signaledValue(), 30);
        f.cpu_signal(2);
        quiet();
        assert_eq!(f.event().signaledValue(), 2, "the GPU signal landed early");
        q.ev.setSignaledValue(1);
        until("the GPU signal lands", || f.event().signaledValue() == 20);
        until("the old event is let go", || old.signaledValue() == u64::MAX);
    }

    #[test]
    fn a_forward_rewind_keeps_waits_released_by_the_cpu() {
        let d = mtl();
        let (f, q) = (Fence::with_mtl(&d, 3).unwrap(), queue(&d));
        q.tl.forward(1, f.forward_target(20), 20);
        let old = f.event();
        f.cpu_signal(1);
        f.cpu_signal(10);
        assert_eq!(old.signaledValue(), 10);
        f.cpu_signal(2);
        q.tl.complete(1);
        assert_eq!(f.event().signaledValue(), 20);
        assert_eq!(old.signaledValue(), u64::MAX);
    }

    #[test]
    fn a_signal_the_cpu_overtook_still_lands_after_a_rewind() {
        let d = mtl();
        let (f, q) = (Fence::with_mtl(&d, 0).unwrap(), queue(&d));
        f.begin_gpu_signal(5, &q.tl, 1, false);
        f.cpu_signal(7);
        f.cpu_signal(1);
        q.ev.setSignaledValue(1);
        until("the GPU signal lands", || f.event().signaledValue() == 5);
    }

    #[test]
    fn a_late_forward_doesnt_undo_a_rewind() {
        let d = mtl();
        let (f, q) = (Fence::with_mtl(&d, 0).unwrap(), queue(&d));
        q.tl.forward(1, f.forward_target(5), 5);
        // Queue::flush_before_wait: the forward goes to the GPU, whose signal lands before the commit's feedback.
        for (t, v) in q.tl.take_unsignalled_forwards(1) {
            assert!(Fence::begin_gpu_signal_state(&t, v, &q.tl, 1, false).1);
        }
        q.tl.gpu_signalled(1);
        q.ev.setSignaledValue(1);
        f.event().setSignaledValue(5);
        f.cpu_signal(0);
        q.tl.complete(1);
        quiet();
        assert_eq!(f.event().signaledValue(), 0);
    }

    #[test]
    fn a_landed_signal_stays_behind_a_rewind() {
        let d = mtl();
        let (f, q) = (Fence::with_mtl(&d, 0).unwrap(), queue(&d));
        // The timeline is there, the fence's own signal right behind it isn't yet (Queue::signal_locked's rewind).
        f.begin_gpu_signal(5, &q.tl, 1, false);
        q.ev.setSignaledValue(1);
        f.cpu_signal(1);
        quiet();
        assert_eq!(f.event().signaledValue(), 1);
    }

    #[test]
    fn signals_of_the_new_event_reach_the_old_one() {
        let d = mtl();
        let (f, q, q2) = (Fence::with_mtl(&d, 3).unwrap(), queue(&d), queue(&d));
        let old = f.begin_gpu_signal(5, &q.tl, 1, false);
        f.event(); // a Wait is called on it
        f.cpu_signal(1);
        // A second queue's shared signal, on the fresh event.
        let new = f.begin_gpu_signal(9, &q2.tl, 1, false);
        assert!(!std::ptr::eq(&*old, &*new));
        q2.ev.setSignaledValue(1);
        new.setSignaledValue(9);
        until("the old event gets the value", || old.signaledValue() == 9);
        q.ev.setSignaledValue(1);
        until("the old event is let go", || old.signaledValue() == u64::MAX);
        assert_eq!(f.event().signaledValue(), 9);
    }

    /// A GPU event only gets the owner's Signals: a Wait whose value the CPU or another queue may still give stays off it.
    #[test]
    fn a_wait_below_the_promised_value_stays_on_the_shared_event() {
        let d = mtl();
        let f = Fence::with_mtl(&d, 0).unwrap();
        f.gpu_promise(3, 7);
        assert!(f.gpu_wait_event(&f.event(), 1, 8).is_none() && f.gate_look(&f.event(), 1).promise.is_none());
        assert!(f.gate_look(&f.event(), 3).promise.is_some());
        assert_eq!(f.gpu_wait_event(&f.event(), 3, 8).is_some(), crate::gpuevent::waits());
    }

    /// Two queues, one Signal as a forward and one on the GPU. A queue Wait for the forward's value is encoded on the
    /// replaced event: the other queue's signal must not let it go.
    #[test]
    fn a_replaced_event_waits_for_the_forward_too() {
        let d = mtl();
        let (f, a, b) = (Fence::with_mtl(&d, 3).unwrap(), queue(&d), queue(&d));
        a.tl.forward(1, f.forward_target(14), 14);
        let old = f.begin_gpu_signal(13, &b.tl, 1, false);
        f.event(); // a Wait is called on it
        f.cpu_signal(1);
        b.ev.setSignaledValue(1);
        until("the GPU signal lands", || f.event().signaledValue() == 13);
        quiet();
        assert_eq!(old.signaledValue(), 13, "a Wait for 14 went before the work it is for");
        a.tl.complete(1);
        assert_eq!(f.event().signaledValue(), 14);
        until("the old event is let go", || old.signaledValue() == u64::MAX);
    }

    /// A value reached and taken back before anyone looked is told once, whether the CPU or a queue brought it.
    #[test]
    fn a_rewind_tells_what_was_reached() {
        let d = mtl();
        let (f, q) = (Fence::with_mtl(&d, 0).unwrap(), queue(&d));
        let look = |r| { let (value, _, passed) = f.look(r); (value, passed) };
        assert_eq!(look(true), (0, 0));
        f.cpu_signal(10);
        f.cpu_signal(3);
        f.cpu_signal(1);
        assert_eq!([look(false), look(true), look(true)], [(1, 0), (1, 10), (1, 0)]);
        q.tl.forward(1, f.forward_target(20), 20);
        q.tl.complete(1);
        f.cpu_signal(5);
        assert_eq!([look(true), look(true)], [(5, 20), (5, 0)]);
        // Going up takes nothing back.
        f.cpu_signal(8);
        assert_eq!(look(true), (8, 0));
    }

    /// No Wait was called on them: replaced events aren't kept, however many Signals are queued. A Wait's is, and gets the value.
    #[test]
    fn rewinds_without_waits_leave_nothing_behind() {
        let d = mtl();
        let (f, q) = (Fence::with_mtl(&d, 0).unwrap(), queue(&d));
        let waited = f.event();
        for v in 1..=50 {
            f.queued(v);
        }
        for _ in 0..200 {
            f.cpu_signal(1);
            f.value();
            f.cpu_signal(0);
        }
        assert_eq!((f.lock().retired.len(), waited.signaledValue()), (1, 1));
        q.tl.forward(1, f.forward_target(50), 50);
        q.tl.complete(1);
        assert_eq!((f.value(), waited.signaledValue()), (50, 50));
        for v in 1..=50 {
            f.dequeued(v);
        }
        assert_eq!((f.lock().retired.len(), waited.signaledValue()), (0, u64::MAX));
    }

    /// Rewound twice: the second event replaced has no signal of its own, but one from before the first rewind is to come.
    #[test]
    fn a_replaced_event_waits_for_signals_of_earlier_ones() {
        let d = mtl();
        let (f, q) = (Fence::with_mtl(&d, 3).unwrap(), queue(&d));
        let first = f.begin_gpu_signal(20, &q.tl, 1, false);
        f.event(); // a Wait is called on it
        f.cpu_signal(2);
        let second = f.event();
        f.cpu_signal(1);
        quiet();
        assert_eq!(second.signaledValue(), 2, "a Wait for 20 went before the work it is for");
        q.ev.setSignaledValue(1);
        until("the GPU signal lands", || f.event().signaledValue() == 20);
        until("the old events are let go", || first.signaledValue() == u64::MAX && second.signaledValue() == u64::MAX);
    }

    /// Forwards registered after the rewind don't hold the replaced event.
    #[test]
    fn a_later_forward_doesnt_hold_a_replaced_event() {
        let d = mtl();
        let (f, q) = (Fence::with_mtl(&d, 3).unwrap(), queue(&d));
        q.tl.forward(1, f.forward_target(5), 5);
        let old = f.event();
        f.cpu_signal(1);
        q.tl.forward(2, f.forward_target(6), 6);
        q.tl.complete(1);
        assert_eq!((f.event().signaledValue(), old.signaledValue()), (5, u64::MAX));
    }

    /// A Signal called before the rewind, encoded by the queue's thread after it: a Wait for it on the replaced event stays until
    /// its work is done, whether it goes as a forward or on the GPU.
    #[test]
    fn a_replaced_event_waits_for_a_queued_signal() {
        for forward in [true, false] {
            let d = mtl();
            let (f, q) = (Fence::with_mtl(&d, 3).unwrap(), queue(&d));
            f.queued(20);
            let old = f.event();
            f.cpu_signal(1);
            assert_eq!(old.signaledValue(), 3, "a Wait for 20 went at the rewind");
            if forward {
                q.tl.forward(1, f.forward_target(20), 20);
            } else {
                f.begin_gpu_signal(20, &q.tl, 1, false);
            }
            f.dequeued(20);
            quiet();
            assert_eq!(old.signaledValue(), 3, "a Wait for 20 went once its Signal was encoded");
            if forward { q.tl.complete(1) } else { q.ev.setSignaledValue(1) }
            until("the Signal lands", || f.event().signaledValue() == 20);
            until("the old event is let go", || old.signaledValue() == u64::MAX);
        }
    }

    /// The same value queued before and after a rewind, encoded in either order; and one called after the rewind holds nothing.
    #[test]
    fn equal_queued_signals_let_the_replaced_event_go_with_the_last() {
        let d = mtl();
        let (f, q) = (Fence::with_mtl(&d, 3).unwrap(), queue(&d));
        f.queued(20);
        let old = f.event();
        f.cpu_signal(1);
        f.queued(20);
        f.queued(30);
        f.dequeued(20);
        assert_eq!(old.signaledValue(), 3);
        q.tl.forward(1, f.forward_target(20), 20);
        f.dequeued(20);
        assert_eq!(old.signaledValue(), 3);
        q.tl.complete(1);
        assert_eq!((f.event().signaledValue(), old.signaledValue()), (20, u64::MAX));
    }

    /// M4DX_GPU_EVENT=0: Wait, then Signal with no commit between.
    #[test]
    fn a_signal_behind_an_uncommitted_wait_lands_with_its_event() {
        let d = mtl();
        let (f, q) = (Fence::with_mtl(&d, 3).unwrap(), queue(&d));
        q.ev.setSignaledValue(1);
        let old = f.begin_gpu_signal(5, &q.tl, 1, true);
        f.event(); // a Wait is called on it
        f.cpu_signal(1);
        f.cpu_signal(10);
        f.cpu_signal(2);
        quiet();
        assert_eq!(f.event().signaledValue(), 2, "the GPU signal landed early");
        old.setSignaledValue(5);
        until("the GPU signal lands", || f.event().signaledValue() == 5);
        until("the old event is let go", || old.signaledValue() == u64::MAX);
    }
}

#[cfg(test)]
mod border_tests {
    use super::*;

    #[test]
    fn a_comparison_border_is_its_red() {
        use MTLSamplerBorderColor as C;
        for (comparison, b, want) in [
            (true, [1.0, 1.0, 1.0, 0.0], C::OpaqueWhite),
            (true, [1.0, 0.0, 0.0, 0.0], C::OpaqueWhite),
            (true, [0.0, 0.0, 0.0, 0.0], C::OpaqueBlack),
            (true, [0.0, 1.0, 1.0, 1.0], C::OpaqueBlack),
            (false, [0.0; 4], C::TransparentBlack),
            (false, [1.0; 4], C::OpaqueWhite),
            (false, [0.0, 0.0, 0.0, 1.0], C::OpaqueBlack),
        ] {
            assert_eq!(border_color(comparison, b), want, "{comparison} {b:?}");
            assert!(border_is_exact(comparison, b));
        }
        assert!(!border_is_exact(true, [0.5, 0.0, 0.0, 1.0]) && !border_is_exact(false, [1.0, 1.0, 1.0, 0.0]));
    }
}
