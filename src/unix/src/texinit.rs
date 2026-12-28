// SPDX-License-Identifier: LGPL-3.0-or-later
//! Zeroed contents for new render-target and depth textures.
//!
//! D3D12 zeroes the memory of new committed resources and new heaps (unless created with
//! D3D12_HEAP_FLAG_CREATE_NOT_ZEROED), and applications read targets they have not written yet: a temporal history on
//! its first frame, for example. (For a placed target that is formally undefined, but it works on Windows.) Metal hands out zeroed memory too, but a losslessly compressed texture does not
//! decode zeroed memory as zeros: on an M2 Pro (macOS 27.2.1) a never-written RGBA16Float texture without ShaderWrite
//! reads NaN, 0, NaN, NaN, an RGBA8 one 1, 0, 1, 1. One such read put NaNs into Horizon Zero Dawn's temporal history when
//! DLSS was switched on during play, and most of the picture stayed black.
//!
//! So each such texture is cleared once, on a queue of its own, before the first commit of any app queue that
//! follows its creation: `before_commit` encodes the clears that are due, and every queue waits (once, on the
//! GPU) for the clears it hasn't waited for yet. The clear queue waits for nothing, so this can't deadlock.
//!
//! Not covered: textures placed over a live resource (a clear would destroy its contents; D3D12 leaves the new one's
//! undefined, and applications initialise aliased targets), textures that are neither render targets nor depth buffers, and CPU-visible ones, placed or committed (shared storage, not compressed).
//! `M4DX_TEX_ZERO=0` turns it off.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::*;

use crate::device::{Device, Mtl, Texture};
use crate::wire;

fn on() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| !std::env::var("M4DX_TEX_ZERO").is_ok_and(|v| v.trim() == "0"))
}

/// A colour attachment with undefined contents (DiscardResource, aliasing) must load as a clear: its texture may be
/// losslessly compressed, so what the pass doesn't write could decode as NaN. On the GPUs where this matters (Apple8,
/// Apple9) ShaderWrite turns compression off, and such a texture reads as ordinary old data, as on other GPUs.
pub fn clear_undefined(t: &Texture) -> bool {
    on() && !t.mtl.usage().contains(MTLTextureUsage::ShaderWrite)
}

/// A device's pending and running clears.
#[derive(Default)]
pub struct TexInit {
    /// Something is in `State::pending` or `State::running` (checked at every commit).
    busy: AtomicBool,
    /// Value of the event after the last committed batch of clears.
    last: AtomicU64,
    st: Mutex<State>,
}

#[derive(Default)]
struct State {
    pending: Vec<Weak<Texture>>,
    gpu: Option<Gpu>,
    running: Vec<Batch>,
}

struct Gpu {
    queue: Mtl<ProtocolObject<dyn MTL4CommandQueue>>,
    event: Mtl<ProtocolObject<dyn MTLSharedEvent>>,
}

/// Clears the GPU may still run: the event value they signal, and what must stay alive until then.
struct Batch {
    value: u64,
    _alloc: Mtl<ProtocolObject<dyn MTL4CommandAllocator>>,
    _cb: Mtl<ProtocolObject<dyn MTL4CommandBuffer>>,
    _texs: Vec<Arc<Texture>>,
}

/// A texture the application created (`flags`: M4DX_TEXTURE_*): cleared before the next commit if it is a
/// colour or depth target with memory of its own.
pub fn created(t: &Arc<Texture>, flags: u32) {
    let target = flags & (wire::M4DX_TEXTURE_RENDER_TARGET | wire::M4DX_TEXTURE_DEPTH_STENCIL) != 0;
    if !on() || !target || !t.alone || flags & wire::M4DX_TEXTURE_CPU_ACCESS != 0 {
        return;
    }
    if matches!(t.ty, MTLTextureType::Type1D | MTLTextureType::Type1DArray) {
        return; // Not renderable in Metal.
    }
    let ti = &t.device.texinit;
    let mut st = ti.st.lock().unwrap_or_else(|e| e.into_inner());
    st.pending.push(Arc::downgrade(t));
    ti.busy.store(true, Ordering::Release);
}

/// Commits the clears that are due. Call after Device::commit_residency and before committing work that may use the
/// textures. Returns what that work has to wait for if `seen` (the caller's last such value) is older.
pub fn before_commit(dev: &Device, seen: &mut u64) -> Option<(Retained<ProtocolObject<dyn MTLSharedEvent>>, u64)> {
    let ti = &dev.texinit;
    if !ti.busy.load(Ordering::Acquire) && ti.last.load(Ordering::Acquire) <= *seen {
        return None;
    }
    let (_done, wait) = {
        let mut st = ti.st.lock().unwrap_or_else(|e| e.into_inner());
        let texs: Vec<Arc<Texture>> = std::mem::take(&mut st.pending).iter().filter_map(Weak::upgrade).collect();
        if !texs.is_empty() {
            // A texture added after the caller's commit_residency must be resident for its clear.
            dev.commit_residency();
            if run(dev, &mut st, ti.last.load(Ordering::Relaxed) + 1, texs).is_none() {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| eprintln!("m4dx: new textures could not be cleared: they start with undefined contents"));
            } else {
                ti.last.fetch_add(1, Ordering::Release);
            }
        }
        let reached = st.gpu.as_ref().map_or(0, |g| g.event.signaledValue());
        let (done, keep): (Vec<Batch>, Vec<Batch>) = std::mem::take(&mut st.running).into_iter().partition(|b| b.value <= reached);
        st.running = keep;
        ti.busy.store(!st.running.is_empty(), Ordering::Release);
        let last = ti.last.load(Ordering::Relaxed);
        let wait = if last > *seen && last > reached { st.gpu.as_ref().map(|g| (g.event.0.clone(), last)) } else { None };
        *seen = last;
        // Finished batches are dropped outside the lock: a texture's Drop touches the residency set.
        (done, wait)
    };
    wait
}

/// Runs the clears that are due and waits for them on the CPU (frame capture and replay, before their own copies; the
/// device's release).
pub fn finish(dev: &Device) {
    dev.commit_residency();
    if let Some((ev, v)) = before_commit(dev, &mut 0) {
        ev.waitUntilSignaledValue_timeoutMS(v, 5000);
        before_commit(dev, &mut 0);
    }
}

fn run(dev: &Device, st: &mut State, value: u64, texs: Vec<Arc<Texture>>) -> Option<()> {
    if st.gpu.is_none() {
        let queue = dev.mtl.newMTL4CommandQueue()?;
        queue.addResidencySet(&dev.residency);
        st.gpu = Some(Gpu { queue: Mtl(queue), event: Mtl(crate::evcount::shared_event(&dev.mtl)?) });
    }
    let g = st.gpu.as_ref()?;
    let alloc = dev.mtl.newCommandAllocator()?;
    let cb = dev.mtl.newCommandBuffer()?;
    cb.beginCommandBufferWithAllocator(&alloc);
    for t in &texs {
        clear(&cb, t);
    }
    cb.endCommandBuffer();
    let mut ptr = std::ptr::NonNull::from(&*cb);
    unsafe { g.queue.commit_count(std::ptr::NonNull::from(&mut ptr), 1) };
    g.queue.signalEvent_value(ProtocolObject::from_ref(&*g.event.0), value);
    crate::passlog::line(|| format!("I {value} {}", texs.len()));
    st.running.push(Batch { value, _alloc: Mtl(alloc), _cb: Mtl(cb), _texs: texs });
    Some(())
}

/// One pass per mip level, all its layers (or depth slices) at once.
fn clear(cb: &ProtocolObject<dyn MTL4CommandBuffer>, t: &Texture) {
    let fmt = t.mtl.pixelFormat();
    let depth = crate::formats::is_depth(fmt);
    for mip in 0..t.mips {
        let rp = MTL4RenderPassDescriptor::new();
        if depth {
            let da = rp.depthAttachment();
            da.setTexture(Some(&t.mtl));
            da.setLevel(mip as _);
            da.setLoadAction(MTLLoadAction::Clear);
            da.setStoreAction(MTLStoreAction::Store);
            da.setClearDepth(0.0);
            if fmt == MTLPixelFormat::Depth32Float_Stencil8 {
                let sa = rp.stencilAttachment();
                sa.setTexture(Some(&t.mtl));
                sa.setLevel(mip as _);
                sa.setLoadAction(MTLLoadAction::Clear);
                sa.setStoreAction(MTLStoreAction::Store);
                sa.setClearStencil(0);
            }
        } else {
            let att = unsafe { rp.colorAttachments().objectAtIndexedSubscript(0) };
            att.setTexture(Some(&t.mtl));
            att.setLevel(mip as _);
            att.setLoadAction(MTLLoadAction::Clear);
            att.setStoreAction(MTLStoreAction::Store);
            att.setClearColor(MTLClearColor { red: 0.0, green: 0.0, blue: 0.0, alpha: 0.0 });
        }
        rp.setRenderTargetWidth((t.width >> mip).max(1) as _);
        rp.setRenderTargetHeight((t.height >> mip).max(1) as _);
        let layers = if t.ty == MTLTextureType::Type3D { (t.depth >> mip).max(1) } else { t.array.max(1) };
        if layers > 1 {
            rp.setRenderTargetArrayLength(layers as _);
        }
        if let Some(enc) = cb.renderCommandEncoderWithDescriptor(&rp) {
            enc.endEncoding();
        }
    }
}

#[cfg(test)]
mod tests {
    //! Which new textures get a clear. Metal objects are made, no GPU work is committed.
    use super::*;
    use crate::device::{Buffer, Heap, TexShape};

    fn pending(dev: &Device) -> usize {
        dev.texinit.st.lock().unwrap().pending.len()
    }

    /// Placed target first, then a buffer over it that the CPU fills, then the first commit: the clear would run in that
    /// commit and zero what the CPU wrote.
    #[test]
    fn no_clear_over_memory_the_cpu_can_write() {
        const SIZE: u64 = 1 << 20;
        let dev = Arc::new(Device::create().expect("Metal device"));
        let shape = TexShape::simple_2d(64, 64, 28, wire::M4DX_TEXTURE_RENDER_TARGET);
        for (kind, clears) in [(wire::M4DX_HEAP_READBACK, 0), (wire::M4DX_HEAP_UPLOAD, 0), (wire::M4DX_HEAP_DEFAULT, 1)] {
            let heap = Arc::new(Heap::create(&dev, SIZE, kind).expect("heap"));
            let t = Arc::new(Texture::create_shaped(&dev, &shape, Some((&heap, 0))).expect("texture"));
            let before = pending(&dev);
            created(&t, shape.flags);
            let b = Buffer::create_placed(&heap, SIZE, 0).expect("buffer");
            assert_eq!(b.cpu_ptr != 0, kind != wire::M4DX_HEAP_DEFAULT);
            assert_eq!(pending(&dev) - before, clears, "heap kind {kind}");
        }
    }
}
