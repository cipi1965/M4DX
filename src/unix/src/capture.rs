// SPDX-License-Identifier: LGPL-3.0-or-later
//! Frame capture for offline replay (tools/replay, research/replay.md).
//!
//! `M4DX_CAPTURE=<dir>` records the unix calls of a window of frames so `m4dx-replay` can re-run them through
//! any M4DX build without Wine or the game. Before the window, only the creation calls of live objects are
//! kept (in memory). At the window start (after Present number `M4DX_CAPTURE_START`, or the first Present
//! after the file `M4DX_CAPTURE_TRIGGER` appears) the GPU is drained and the file gets: every live object's
//! creation call, the contents of every heap, committed buffer and committed texture, and fence values. Then
//! every unix call of the next `M4DX_CAPTURE_FRAMES` presents is appended in order (calls are serialised
//! during the window), with the CPU writes to upload memory found by diffing it against a shadow copy before
//! each submit. The live back buffer is saved at each Present as `live/frame_NNN.png`, the reference image.
//!
//! When `M4DX_CAPTURE` is unset, `on()` is the only cost: one relaxed load and branch per unix call.
use std::collections::HashMap;
use std::ffi::c_void;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::*;

use crate::device::{Buffer, Device, Fence, Heap, Mtl, Texture};
use crate::handles::{self, Object};
use crate::queue::Queue;
use crate::swapchain::Swapchain;
use crate::{NTSTATUS, UnixEntry, wire};

static ON: AtomicBool = AtomicBool::new(false);

/// True when this process captures (M4DX_CAPTURE set at load time).
#[inline(always)]
pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

extern "C" fn init() {
    if std::env::var_os("M4DX_CAPTURE").is_some_and(|v| !v.is_empty()) {
        ON.store(true, Ordering::Relaxed);
    }
}

#[used]
#[unsafe(link_section = "__DATA,__mod_init_func")]
static INIT: extern "C" fn() = init;

/// The capture file format, shared with the replayer.
pub mod fmt {
    use std::mem::{offset_of, size_of};

    use crate::wire::*;

    pub const MAGIC: &[u8; 8] = b"M4DXCAP1";
    /// Record header: kind u32, aux u32, payload length u64; then the payload.
    pub const K_CALL: u32 = 1; // aux = call id. seq u64, status u32, nblobs u32, extra u64, params_len u64, params, (len u64, bytes)*
    pub const K_MEM: u32 = 2; // region seq u64, offset u64, bytes
    pub const K_SNAP: u32 = 3; // aux = M4DX_HEAP_*. object seq u64, offset u64, bytes (raw heap / committed buffer contents)
    pub const K_TEX: u32 = 4; // TexHeader, bytes
    pub const K_FENCE: u32 = 5; // fence seq u64, value u64
    pub const K_MARK: u32 = 6; // aux = MARK_*
    pub const K_BBID: u32 = 7; // swapchain seq u64, index u64, old resource id u64
    pub const MARK_WINDOW: u32 = 1;
    pub const MARK_END: u32 = 2;
    /// `extra` of a texture creation (since 2026-12-24): this bit, the MTLTextureUsage it was created with (low 32
    /// bits) and M4DX_RT_COMPRESS's decision (bit 32). The heap contents are raw, so they only fit that layout.
    pub const EXTRA_LAYOUT: u64 = 1 << 63;
    /// K_TEX index for a plain texture (otherwise the back buffer index of a swapchain).
    pub const TEX_SELF: u32 = u32::MAX;

    #[repr(C)]
    #[derive(Clone, Copy, Default, Debug)]
    pub struct TexHeader {
        pub seq: u64,
        pub index: u32,
        pub mip: u32,
        pub slice: u32,
        pub plane: u32,
        pub w: u32,
        pub h: u32,
        pub d: u32,
        pub bpr: u32,
        pub bpi: u32,
        pub pad: u32,
    }

    pub fn params_size(call: u32) -> usize {
        match call {
            M4DX_CALL_DEVICE_CREATE => size_of::<m4dx_device_create_params>(),
            M4DX_CALL_OBJECT_RELEASE => size_of::<m4dx_object_release_params>(),
            M4DX_CALL_QUEUE_CREATE => size_of::<m4dx_queue_create_params>(),
            M4DX_CALL_TEXTURE_CREATE => size_of::<m4dx_texture_create_params>(),
            M4DX_CALL_SWAPCHAIN_CREATE => size_of::<m4dx_swapchain_create_params>(),
            M4DX_CALL_SWAPCHAIN_PRESENT => size_of::<m4dx_swapchain_present_params>(),
            M4DX_CALL_QUEUE_SUBMIT => size_of::<m4dx_queue_submit_params>(),
            M4DX_CALL_FENCE_CREATE => size_of::<m4dx_fence_create_params>(),
            M4DX_CALL_QUEUE_SIGNAL | M4DX_CALL_QUEUE_WAIT => size_of::<m4dx_queue_fence_params>(),
            M4DX_CALL_FENCE_GET => size_of::<m4dx_fence_get_params>(),
            M4DX_CALL_FENCE_WAIT => size_of::<m4dx_fence_wait_params>(),
            M4DX_CALL_BUFFER_CREATE => size_of::<m4dx_buffer_create_params>(),
            M4DX_CALL_ROOTSIG_CREATE => size_of::<m4dx_rootsig_create_params>(),
            M4DX_CALL_PIPELINE_CREATE_GRAPHICS => size_of::<m4dx_pipeline_create_graphics_params>(),
            M4DX_CALL_SAMPLER_CREATE => size_of::<m4dx_sampler_create_params>(),
            M4DX_CALL_VIEW_CREATE => size_of::<m4dx_view_create_params>(),
            M4DX_CALL_PIPELINE_CREATE_COMPUTE => size_of::<m4dx_pipeline_create_compute_params>(),
            M4DX_CALL_HEAP_CREATE => size_of::<m4dx_heap_create_params>(),
            M4DX_CALL_BUFFER_VIEW_CREATE => size_of::<m4dx_buffer_view_create_params>(),
            M4DX_CALL_SWAPCHAIN_RESIZE => size_of::<m4dx_swapchain_resize_params>(),
            M4DX_CALL_TEXTURE_RW => size_of::<m4dx_texture_rw_params>(),
            M4DX_CALL_ALLOCATOR_CREATE => size_of::<m4dx_allocator_create_params>(),
            M4DX_CALL_ALLOCATOR_RESET => size_of::<m4dx_allocator_reset_params>(),
            M4DX_CALL_LIST_ENCODE => size_of::<m4dx_list_encode_params>(),
            M4DX_CALL_LIST_RELEASE => size_of::<m4dx_list_release_params>(),
            _ => 0, // not recorded (probe, queries, debug hooks)
        }
    }

    /// Offsets of the object handles a call takes (inputs) and returns (outputs) in its params.
    pub fn handle_fields(call: u32) -> (Vec<usize>, Vec<usize>) {
        macro_rules! o {
            ($t:ty, $f:ident) => {
                offset_of!($t, $f)
            };
        }
        match call {
            M4DX_CALL_DEVICE_CREATE => (vec![], vec![o!(m4dx_device_create_params, device)]),
            M4DX_CALL_OBJECT_RELEASE => (vec![o!(m4dx_object_release_params, handle)], vec![]),
            M4DX_CALL_QUEUE_CREATE => (vec![o!(m4dx_queue_create_params, device)], vec![o!(m4dx_queue_create_params, queue)]),
            M4DX_CALL_TEXTURE_CREATE => (
                vec![o!(m4dx_texture_create_params, device), o!(m4dx_texture_create_params, heap)],
                vec![o!(m4dx_texture_create_params, texture)],
            ),
            M4DX_CALL_SWAPCHAIN_CREATE => {
                let bb = o!(m4dx_swapchain_create_params, back_buffers);
                let mut out = vec![o!(m4dx_swapchain_create_params, swapchain)];
                out.extend((0..M4DX_MAX_BACK_BUFFERS as usize).map(|i| bb + 8 * i));
                (vec![o!(m4dx_swapchain_create_params, device), o!(m4dx_swapchain_create_params, queue)], out)
            }
            M4DX_CALL_SWAPCHAIN_PRESENT => (vec![o!(m4dx_swapchain_present_params, swapchain)], vec![]),
            M4DX_CALL_QUEUE_SUBMIT => (vec![o!(m4dx_queue_submit_params, queue)], vec![]),
            M4DX_CALL_FENCE_CREATE => (vec![o!(m4dx_fence_create_params, device)], vec![o!(m4dx_fence_create_params, fence)]),
            M4DX_CALL_QUEUE_SIGNAL | M4DX_CALL_QUEUE_WAIT => (vec![o!(m4dx_queue_fence_params, queue), o!(m4dx_queue_fence_params, fence)], vec![]),
            M4DX_CALL_FENCE_GET => (vec![o!(m4dx_fence_get_params, fence)], vec![]),
            M4DX_CALL_FENCE_WAIT => (vec![o!(m4dx_fence_wait_params, fence)], vec![]),
            M4DX_CALL_BUFFER_CREATE => (
                vec![o!(m4dx_buffer_create_params, device), o!(m4dx_buffer_create_params, placed_heap)],
                vec![o!(m4dx_buffer_create_params, buffer)],
            ),
            M4DX_CALL_ROOTSIG_CREATE => (vec![o!(m4dx_rootsig_create_params, device)], vec![o!(m4dx_rootsig_create_params, rootsig)]),
            M4DX_CALL_PIPELINE_CREATE_GRAPHICS => (
                vec![o!(m4dx_pipeline_create_graphics_params, device), o!(m4dx_pipeline_create_graphics_params, rootsig)],
                vec![o!(m4dx_pipeline_create_graphics_params, pipeline)],
            ),
            M4DX_CALL_SAMPLER_CREATE => (vec![o!(m4dx_sampler_create_params, device)], vec![o!(m4dx_sampler_create_params, sampler)]),
            M4DX_CALL_VIEW_CREATE => (vec![o!(m4dx_view_create_params, texture)], vec![o!(m4dx_view_create_params, view)]),
            M4DX_CALL_PIPELINE_CREATE_COMPUTE => (
                vec![o!(m4dx_pipeline_create_compute_params, device), o!(m4dx_pipeline_create_compute_params, rootsig)],
                vec![o!(m4dx_pipeline_create_compute_params, pipeline)],
            ),
            M4DX_CALL_HEAP_CREATE => (vec![o!(m4dx_heap_create_params, device)], vec![o!(m4dx_heap_create_params, out_heap)]),
            M4DX_CALL_BUFFER_VIEW_CREATE => (vec![o!(m4dx_buffer_view_create_params, buffer)], vec![o!(m4dx_buffer_view_create_params, view)]),
            M4DX_CALL_SWAPCHAIN_RESIZE => {
                let bb = o!(m4dx_swapchain_resize_params, back_buffers);
                (vec![o!(m4dx_swapchain_resize_params, swapchain)], (0..M4DX_MAX_BACK_BUFFERS as usize).map(|i| bb + 8 * i).collect())
            }
            M4DX_CALL_TEXTURE_RW => (vec![o!(m4dx_texture_rw_params, texture)], vec![]),
            M4DX_CALL_ALLOCATOR_CREATE => (vec![o!(m4dx_allocator_create_params, device)], vec![o!(m4dx_allocator_create_params, allocator)]),
            M4DX_CALL_ALLOCATOR_RESET => (vec![o!(m4dx_allocator_reset_params, allocator)], vec![]),
            M4DX_CALL_LIST_ENCODE => (vec![o!(m4dx_list_encode_params, allocator)], vec![o!(m4dx_list_encode_params, enc)]),
            M4DX_CALL_LIST_RELEASE => (vec![o!(m4dx_list_release_params, enc)], vec![]),
            _ => (vec![], vec![]),
        }
    }

    pub fn rd<T: Copy>(b: &[u8]) -> T {
        assert!(b.len() >= size_of::<T>());
        unsafe { std::ptr::read_unaligned(b.as_ptr() as *const T) }
    }
    pub fn u64_at(b: &[u8], off: usize) -> u64 {
        u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
    }
    pub fn set_u64(b: &mut [u8], off: usize, v: u64) {
        b[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }

    /// Pointer fields (offset in params, bytes) whose memory a call reads. QUEUE_SUBMIT is special: its list
    /// array, then each list's stream. TEXTURE_RW writes need the texture's format (`rw_len`).
    pub fn blob_fields(call: u32, p: &[u8], rw_len: usize) -> Vec<(usize, usize)> {
        macro_rules! o {
            ($t:ty, $f:ident) => {
                offset_of!($t, $f)
            };
        }
        match call {
            M4DX_CALL_ROOTSIG_CREATE => {
                let r: m4dx_rootsig_create_params = rd(p);
                vec![
                    (o!(m4dx_rootsig_create_params, params), r.param_count as usize * size_of::<m4dx_root_param>()),
                    (o!(m4dx_rootsig_create_params, ranges), r.range_count as usize * size_of::<m4dx_root_range>()),
                    (o!(m4dx_rootsig_create_params, samplers), r.sampler_count as usize * size_of::<m4dx_static_sampler>()),
                ]
            }
            M4DX_CALL_PIPELINE_CREATE_GRAPHICS => {
                let g: m4dx_pipeline_create_graphics_params = rd(p);
                type G = m4dx_pipeline_create_graphics_params;
                vec![
                    (o!(G, vs), g.vs_size as usize),
                    (o!(G, ps), g.ps_size as usize),
                    (o!(G, gs), g.gs_size as usize),
                    (o!(G, hs), g.hs_size as usize),
                    (o!(G, ds), g.ds_size as usize),
                    (o!(G, so_entries), g.so_entry_count as usize * size_of::<m4dx_so_entry>()),
                    (o!(G, input), g.input_count as usize * size_of::<m4dx_input_element>()),
                ]
            }
            M4DX_CALL_PIPELINE_CREATE_COMPUTE => {
                let c: m4dx_pipeline_create_compute_params = rd(p);
                vec![(o!(m4dx_pipeline_create_compute_params, cs), c.cs_size as usize)]
            }
            M4DX_CALL_LIST_ENCODE => {
                let l: m4dx_list_encode_params = rd(p);
                vec![(o!(m4dx_list_encode_params, data), l.size as usize)]
            }
            M4DX_CALL_TEXTURE_RW => {
                let t: m4dx_texture_rw_params = rd(p);
                vec![(o!(m4dx_texture_rw_params, data), if t.write != 0 { rw_len } else { 0 })]
            }
            _ => vec![],
        }
    }

    /// Bytes a TEXTURE_RW write reads for a texture of `fmt`.
    pub fn rw_len(t: &m4dx_texture_rw_params, fmt: objc2_metal::MTLPixelFormat) -> usize {
        let (w, h, d) = (t.w.max(1) as usize, t.h.max(1) as usize, t.d.max(1) as usize);
        let (row, rows) = match crate::formats::block_info(fmt) {
            Some((bw, bpb)) => (w.div_ceil(bw as usize) * bpb as usize, h.div_ceil(bw as usize)),
            None => (w * crate::formats::bytes_per_element(fmt).unwrap_or(4) as usize, h),
        };
        (d - 1) * t.depth_pitch as usize + (rows - 1) * t.row_pitch as usize + row
    }

    /// Calls that create objects (recorded before the window while their objects live).
    pub fn creates(call: u32) -> bool {
        matches!(
            call,
            M4DX_CALL_DEVICE_CREATE
                | M4DX_CALL_QUEUE_CREATE
                | M4DX_CALL_TEXTURE_CREATE
                | M4DX_CALL_SWAPCHAIN_CREATE
                | M4DX_CALL_FENCE_CREATE
                | M4DX_CALL_BUFFER_CREATE
                | M4DX_CALL_ROOTSIG_CREATE
                | M4DX_CALL_PIPELINE_CREATE_GRAPHICS
                | M4DX_CALL_SAMPLER_CREATE
                | M4DX_CALL_VIEW_CREATE
                | M4DX_CALL_PIPELINE_CREATE_COMPUTE
                | M4DX_CALL_HEAP_CREATE
                | M4DX_CALL_BUFFER_VIEW_CREATE
                | M4DX_CALL_SWAPCHAIN_RESIZE
                | M4DX_CALL_ALLOCATOR_CREATE
                | M4DX_CALL_LIST_ENCODE
        )
    }

    /// Bytes per texel (or (block width, bytes per block)) of one plane, for staging copies.
    pub fn texel_layout(f: objc2_metal::MTLPixelFormat, plane: u32) -> Option<(u32, u32)> {
        use objc2_metal::MTLPixelFormat as F;
        if let Some(b) = crate::formats::block_info(f) {
            return Some(b);
        }
        Some(match f {
            F::Depth32Float_Stencil8 => (1, if plane == 1 { 1 } else { 4 }),
            F::Depth32Float => (1, 4),
            F::Depth16Unorm => (1, 2),
            F::Stencil8 | F::X32_Stencil8 => (1, 1),
            _ => (1, crate::formats::bytes_per_element(f)?),
        })
    }

    pub fn planes(f: objc2_metal::MTLPixelFormat) -> u32 {
        if f == objc2_metal::MTLPixelFormat::Depth32Float_Stencil8 { 2 } else { 1 }
    }

    pub fn plane_option(f: objc2_metal::MTLPixelFormat, plane: u32) -> objc2_metal::MTLBlitOption {
        if f == objc2_metal::MTLPixelFormat::Depth32Float_Stencil8 {
            if plane == 1 { objc2_metal::MTLBlitOption::StencilFromDepthStencil } else { objc2_metal::MTLBlitOption::DepthFromDepthStencil }
        } else {
            objc2_metal::MTLBlitOption::None
        }
    }

    /// The subresources of a texture as (mip, slice, plane, w, h, d, bpr, bpi); None if a format can't be staged.
    pub fn subresources(f: objc2_metal::MTLPixelFormat, width: u32, height: u32, depth: u32, mips: u32, slices: u32) -> Option<Vec<[u32; 8]>> {
        let mut v = Vec::new();
        for plane in 0..planes(f) {
            let (bw, bpb) = texel_layout(f, plane)?;
            for mip in 0..mips.max(1) {
                let (w, h, d) = ((width >> mip).max(1), (height >> mip).max(1), (depth >> mip).max(1));
                let bpr = w.div_ceil(bw) * bpb;
                let bpi = bpr * h.div_ceil(bw);
                for slice in 0..slices.max(1) {
                    v.push([mip, slice, plane, w, h, d, bpr, bpi]);
                }
            }
        }
        Some(v)
    }
}

use fmt::*;

/// PNG of 8-bit RGBA rows (reference and replay images). No filtering, so tools/replay/compare.py decodes it
/// with zlib alone.
pub fn write_png(path: &std::path::Path, w: u32, h: u32, rgba: &[u8]) -> std::io::Result<()> {
    let f = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut e = png::Encoder::new(f, w, h);
    e.set_color(png::ColorType::Rgba);
    e.set_depth(png::BitDepth::Eight);
    e.set_compression(png::Compression::Fast); // sets a filter too: override it after
    e.set_filter(png::Filter::NoFilter);
    let mut wr = e.write_header().map_err(std::io::Error::other)?;
    wr.write_image_data(rgba).map_err(std::io::Error::other)?;
    Ok(())
}

/// Reads a back buffer as 8-bit RGBA after waiting for its queue.
pub fn read_back_buffer(sc: &Swapchain, index: u32) -> Option<(u32, u32, Vec<u8>)> {
    let bb = sc.back_buffers.lock().unwrap().get(index as usize).cloned()?;
    {
        let st = sc.queue.lock();
        sc.queue.wait_idle(&st);
    }
    let px = sc.queue.device.debug_read_image(&bb)?;
    // Opaque alpha: images compare colour only.
    let px = px.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2], 255]).collect();
    Some((bb.width, bb.height, px))
}

/// Builds a K_CALL payload from params (after the call) and the memory they point to.
pub fn call_payload(call: u32, seq: u64, status: NTSTATUS, params: &[u8], extra: u64) -> Vec<u8> {
    let mut blobs: Vec<&[u8]> = Vec::new();
    let mut lists_storage: Vec<u8> = Vec::new();
    if call == wire::M4DX_CALL_QUEUE_SUBMIT {
        let s: wire::m4dx_queue_submit_params = rd(params);
        if s.lists != 0 && s.count != 0 {
            let n = s.count as usize * size_of::<wire::m4dx_cmd_list>();
            lists_storage.extend_from_slice(unsafe { std::slice::from_raw_parts(s.lists as *const u8, n) });
        }
    } else {
        let rw_len = if call == wire::M4DX_CALL_TEXTURE_RW {
            let t: wire::m4dx_texture_rw_params = rd(params);
            unsafe { handles::texture(t.texture) }.map_or(0, |tex| rw_len(&t, tex.mtl.pixelFormat()))
        } else {
            0
        };
        for (off, len) in blob_fields(call, params, rw_len) {
            let ptr = u64_at(params, off);
            blobs.push(if ptr == 0 || len == 0 { &[] } else { unsafe { std::slice::from_raw_parts(ptr as *const u8, len) } });
        }
    }
    let mut stream_blobs: Vec<&[u8]> = Vec::new();
    if call == wire::M4DX_CALL_QUEUE_SUBMIT {
        for l in lists_storage.chunks_exact(size_of::<wire::m4dx_cmd_list>()) {
            let l: wire::m4dx_cmd_list = rd(l);
            stream_blobs.push(if l.data == 0 || l.size == 0 { &[] } else { unsafe { std::slice::from_raw_parts(l.data as *const u8, l.size as usize) } });
        }
        blobs.push(&lists_storage);
        blobs.extend(stream_blobs.iter().copied());
    }
    let total = 32 + params.len() + blobs.iter().map(|b| 8 + b.len()).sum::<usize>();
    let mut v = Vec::with_capacity(total);
    v.extend_from_slice(&seq.to_le_bytes());
    v.extend_from_slice(&status.to_le_bytes());
    v.extend_from_slice(&(blobs.len() as u32).to_le_bytes());
    v.extend_from_slice(&extra.to_le_bytes());
    v.extend_from_slice(&(params.len() as u64).to_le_bytes());
    v.extend_from_slice(params);
    for b in &blobs {
        v.extend_from_slice(&(b.len() as u64).to_le_bytes());
        v.extend_from_slice(b);
    }
    v
}

// ------------------------------------------------------------------------------------------- capture state

#[derive(Clone)]
enum Obj {
    None,
    Device(Weak<Device>),
    Queue(Weak<Queue>),
    Heap(Weak<Heap>),
    /// Committed buffer (placed ones are covered by their heap).
    Buffer(Weak<Buffer>, u32),
    /// Committed texture (placed ones are covered by their heap).
    Texture(Weak<Texture>),
    Fence(Weak<Fence>),
    Swapchain(Weak<Swapchain>),
}

struct Rec {
    seq: u64,
    call: u32,
    payload: Vec<u8>,
    _deps: Vec<Arc<Rec>>,
    obj: Obj,
}

/// CPU-visible memory diffed before each submit during the window.
struct Region {
    seq: u64,
    ptr: *mut u8,
    len: usize,
    shadow: Vec<u8>,
    alive: RegionOwner,
    _alias: Option<Mtl<ProtocolObject<dyn MTLBuffer>>>,
}
enum RegionOwner {
    Heap(Weak<Heap>),
    Buffer(Weak<Buffer>),
}
impl RegionOwner {
    fn alive(&self) -> bool {
        match self {
            RegionOwner::Heap(w) => w.strong_count() > 0,
            RegionOwner::Buffer(w) => w.strong_count() > 0,
        }
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Phase {
    Before,
    Window,
    Done,
}

struct St {
    dir: PathBuf,
    start: u64,
    frames: u64,
    trigger: Option<PathBuf>,
    presents: u64,
    window_frames: u64,
    seq: u64,
    live: HashMap<u64, Arc<Rec>>,
    out: Option<std::io::BufWriter<std::fs::File>>,
    written: u64,
    regions: Vec<Region>,
    t_start: Option<std::time::Instant>,
    snapshot_secs: f64,
    snapshot_bytes: u64,
    mem_bytes: u64,
    diff_secs: f64,
    calls: u64,
    warned_msaa: u32,
    /// Private heap memory without a live resource, not written.
    unused_bytes: u64,
}
unsafe impl Send for St {}

static PHASE: AtomicU8 = AtomicU8::new(0);
static CALLS: RwLock<()> = RwLock::new(());
static STATE: Mutex<Option<St>> = Mutex::new(None);

fn phase() -> Phase {
    match PHASE.load(Ordering::Acquire) {
        0 => Phase::Before,
        1 => Phase::Window,
        _ => Phase::Done,
    }
}

fn with_state<R>(f: impl FnOnce(&mut St) -> R) -> R {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = g.get_or_insert_with(|| {
        let dir = PathBuf::from(std::env::var_os("M4DX_CAPTURE").unwrap_or_default());
        let num = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
        let trigger = std::env::var_os("M4DX_CAPTURE_TRIGGER").map(PathBuf::from);
        let start = num("M4DX_CAPTURE_START", if trigger.is_some() { u64::MAX } else { 600 });
        let frames = num("M4DX_CAPTURE_FRAMES", 60);
        eprintln!("m4dx: capture to {} armed: {} frames after present {}{}", dir.display(), frames, start, trigger.as_ref().map_or(String::new(), |t| format!(" or trigger file {}", t.display())));
        St {
            dir,
            start,
            frames,
            trigger,
            presents: 0,
            window_frames: 0,
            seq: 0,
            live: HashMap::new(),
            out: None,
            written: 0,
            regions: Vec::new(),
            t_start: None,
            snapshot_secs: 0.0,
            snapshot_bytes: 0,
            mem_bytes: 0,
            diff_secs: 0.0,
            calls: 0,
            warned_msaa: 0,
            unused_bytes: 0,
        }
    });
    f(st)
}

impl St {
    fn record(&mut self, kind: u32, aux: u32, payload: &[&[u8]]) {
        let Some(out) = self.out.as_mut() else { return };
        let len: usize = payload.iter().map(|p| p.len()).sum();
        let mut hdr = [0u8; 16];
        hdr[0..4].copy_from_slice(&kind.to_le_bytes());
        hdr[4..8].copy_from_slice(&aux.to_le_bytes());
        hdr[8..16].copy_from_slice(&(len as u64).to_le_bytes());
        let r = out.write_all(&hdr).and_then(|_| payload.iter().try_for_each(|p| out.write_all(p)));
        if let Err(e) = r {
            eprintln!("m4dx: capture write failed: {e}; capture stopped");
            self.out = None;
            PHASE.store(2, Ordering::Release);
        }
        self.written += 16 + len as u64;
    }
}

fn obj_of(call: u32, params: &[u8]) -> Obj {
    let (_, outs) = handle_fields(call);
    let Some(&first) = outs.first() else { return Obj::None };
    let h = u64_at(params, first);
    match unsafe { handles::get(h) } {
        Some(Object::Device(d)) => Obj::Device(Arc::downgrade(d)),
        Some(Object::Queue(q)) => Obj::Queue(Arc::downgrade(q)),
        Some(Object::Heap(hp)) => Obj::Heap(Arc::downgrade(hp)),
        Some(Object::Buffer(b)) if call == wire::M4DX_CALL_BUFFER_CREATE => {
            let p: wire::m4dx_buffer_create_params = rd(params);
            if p.placed_heap == 0 { Obj::Buffer(Arc::downgrade(b), p.heap) } else { Obj::None }
        }
        Some(Object::Texture(t)) if t.heap.is_none() && call == wire::M4DX_CALL_TEXTURE_CREATE => Obj::Texture(Arc::downgrade(t)),
        Some(Object::Fence(f)) => Obj::Fence(Arc::downgrade(f)),
        Some(Object::Swapchain(s)) => Obj::Swapchain(Arc::downgrade(s)),
        _ => Obj::None,
    }
}

/// Keeps the creation calls of live objects (before and during the window).
fn track(st: &mut St, call: u32, seq: u64, params: &[u8], payload: Option<Vec<u8>>, extra: u64) {
    match call {
        wire::M4DX_CALL_OBJECT_RELEASE | wire::M4DX_CALL_LIST_RELEASE => {
            st.live.remove(&u64_at(params, 0));
        }
        wire::M4DX_CALL_QUEUE_SUBMIT => {
            // Lists encoded at Close are committed once: later submissions use the stream (the replayer maps
            // the handle to 0, which does the same).
            let s: wire::m4dx_queue_submit_params = rd(params);
            if s.lists != 0 {
                let lists = unsafe { std::slice::from_raw_parts(s.lists as *const wire::m4dx_cmd_list, s.count as usize) };
                for l in lists {
                    if l.enc != 0 {
                        st.live.remove(&l.enc);
                    }
                }
            }
        }
        c if creates(c) => {
            let (ins, outs) = handle_fields(c);
            let outs: Vec<u64> = outs.iter().map(|&o| u64_at(params, o)).filter(|&h| h != 0).collect();
            if outs.is_empty() {
                return; // VIEW_CREATE of the whole texture, deferred LIST_ENCODE
            }
            let deps: Vec<Arc<Rec>> = ins.iter().filter_map(|&o| st.live.get(&u64_at(params, o)).cloned()).collect();
            let payload = payload.unwrap_or_else(|| call_payload(c, seq, 0, params, extra));
            let rec = Arc::new(Rec { seq, call: c, payload, _deps: deps, obj: obj_of(c, params) });
            for h in outs {
                st.live.insert(h, rec.clone());
            }
        }
        _ => {}
    }
}

fn extra_of(call: u32, params: &[u8]) -> u64 {
    if call == wire::M4DX_CALL_HEAP_CREATE {
        let p: wire::m4dx_heap_create_params = rd(params);
        if let Some(h) = unsafe { handles::heap(p.out_heap) } {
            return h.va;
        }
    }
    if call == wire::M4DX_CALL_TEXTURE_CREATE {
        let p: wire::m4dx_texture_create_params = rd(params);
        if let Some(t) = unsafe { handles::texture(p.texture) } {
            return EXTRA_LAYOUT | (t.rtc.as_ref().is_some_and(|r| r.compressed) as u64) << 32 | t.mtl.usage().bits() as u64;
        }
    }
    0
}

/// The capture wrapper around every unix call (lib.rs `entry`).
pub fn call(id: u32, args: *mut c_void, f: UnixEntry) -> NTSTATUS {
    let psize = params_size(id);
    match phase() {
        Phase::Done => unsafe { f(args) },
        _ if psize == 0 || args.is_null() => unsafe { f(args) },
        // Waits change nothing the snapshot needs, and may block on another thread's signal.
        Phase::Before if id == wire::M4DX_CALL_FENCE_WAIT || id == wire::M4DX_CALL_FENCE_GET => unsafe { f(args) },
        Phase::Before => {
            let guard = CALLS.read().unwrap_or_else(|e| e.into_inner());
            let status = unsafe { f(args) };
            let params = unsafe { std::slice::from_raw_parts(args as *const u8, psize) };
            let mut start = false;
            if status == 0 {
                with_state(|st| {
                    st.seq += 1;
                    let seq = st.seq;
                    if creates(id) || matches!(id, wire::M4DX_CALL_OBJECT_RELEASE | wire::M4DX_CALL_LIST_RELEASE | wire::M4DX_CALL_QUEUE_SUBMIT) {
                        let extra = extra_of(id, params);
                        track(st, id, seq, params, None, extra);
                    }
                    if id == wire::M4DX_CALL_SWAPCHAIN_PRESENT {
                        st.presents += 1;
                        start = st.presents >= st.start || st.trigger.as_ref().is_some_and(|t| t.exists());
                    }
                });
            }
            drop(guard);
            if start {
                let _w = CALLS.write().unwrap_or_else(|e| e.into_inner());
                if phase() == Phase::Before {
                    with_state(begin_window);
                }
            }
            status
        }
        Phase::Window => {
            if id == wire::M4DX_CALL_FENCE_WAIT {
                // Blocking: other threads may have to signal. Recorded when it returns.
                let status = unsafe { f(args) };
                let _w = CALLS.write().unwrap_or_else(|e| e.into_inner());
                if phase() == Phase::Window {
                    with_state(|st| window_record(st, id, status, args, psize));
                }
                return status;
            }
            let _w = CALLS.write().unwrap_or_else(|e| e.into_inner());
            if phase() != Phase::Window {
                return unsafe { f(args) };
            }
            with_state(|st| {
                let cpu_signal = id == wire::M4DX_CALL_QUEUE_SIGNAL && rd::<wire::m4dx_queue_fence_params>(unsafe { std::slice::from_raw_parts(args as *const u8, psize) }).queue == 0;
                if id == wire::M4DX_CALL_QUEUE_SUBMIT || cpu_signal {
                    diff_regions(st);
                }
                if id == wire::M4DX_CALL_SWAPCHAIN_PRESENT {
                    let p: wire::m4dx_swapchain_present_params = rd(unsafe { std::slice::from_raw_parts(args as *const u8, psize) });
                    if let Some(sc) = unsafe { handles::swapchain(p.swapchain) } {
                        match read_back_buffer(&sc, p.index) {
                            Some((w, h, px)) => {
                                let path = st.dir.join("live").join(format!("frame_{:03}.png", st.window_frames));
                                if let Err(e) = write_png(&path, w, h, &px) {
                                    eprintln!("m4dx: capture: {}: {e}", path.display());
                                }
                            }
                            None => eprintln!("m4dx: capture: back buffer readback failed"),
                        }
                    }
                }
            });
            let status = unsafe { f(args) };
            with_state(|st| {
                window_record(st, id, status, args, psize);
                if id == wire::M4DX_CALL_SWAPCHAIN_PRESENT {
                    st.window_frames += 1;
                    if st.window_frames >= st.frames {
                        end_window(st);
                    }
                }
            });
            status
        }
    }
}

fn window_record(st: &mut St, id: u32, status: NTSTATUS, args: *mut c_void, psize: usize) {
    let params = unsafe { std::slice::from_raw_parts(args as *const u8, psize) };
    st.seq += 1;
    st.calls += 1;
    let seq = st.seq;
    let extra = extra_of(id, params);
    let payload = call_payload(id, seq, status, params, extra);
    st.record(K_CALL, id, &[&payload]);
    if status == 0 {
        if creates(id) {
            add_region_for(st, id, seq, params);
        }
        track(st, id, seq, params, Some(payload), extra);
    }
}

/// Upload memory created during the window: diffed from zero.
fn add_region_for(st: &mut St, id: u32, seq: u64, params: &[u8]) {
    match id {
        wire::M4DX_CALL_HEAP_CREATE => {
            let p: wire::m4dx_heap_create_params = rd(params);
            if let Some(h) = unsafe { handles::heap(p.out_heap) } {
                if let Some(r) = heap_region(&h, seq) {
                    st.regions.push(Region { shadow: vec![0; r.len], ..r });
                }
            }
        }
        wire::M4DX_CALL_BUFFER_CREATE => {
            let p: wire::m4dx_buffer_create_params = rd(params);
            if p.placed_heap == 0 && p.heap != wire::M4DX_HEAP_DEFAULT {
                if let Some(b) = unsafe { handles::buffer(p.buffer) } {
                    let len = b.mtl.length();
                    st.regions.push(Region { seq, ptr: b.cpu_ptr as *mut u8, len, shadow: vec![0; len], alive: RegionOwner::Buffer(Arc::downgrade(&b)), _alias: None });
                }
            }
        }
        _ => {}
    }
}

/// A heap's CPU-visible region (upload heaps through an aliasing buffer, host heaps directly); shadow empty.
fn heap_region(h: &Arc<Heap>, seq: u64) -> Option<Region> {
    if h.host != 0 {
        return Some(Region { seq, ptr: h.host as *mut u8, len: h.size as usize, shadow: Vec::new(), alive: RegionOwner::Heap(Arc::downgrade(h)), _alias: None });
    }
    if h.kind == wire::M4DX_HEAP_DEFAULT {
        return None;
    }
    let alias = heap_alias(h)?;
    let ptr = alias.contents().as_ptr() as *mut u8;
    Some(Region { seq, ptr, len: h.size as usize, shadow: Vec::new(), alive: RegionOwner::Heap(Arc::downgrade(h)), _alias: Some(Mtl(alias)) })
}

/// A buffer over the whole of a Metal heap (offset 0 .. size, after the 64 KiB alignment pad).
pub fn heap_alias(h: &Heap) -> Option<Retained<ProtocolObject<dyn MTLBuffer>>> {
    let m = h.mtl.as_ref()?;
    let opts = crate::device::storage_options(h.kind) | MTLResourceOptions::HazardTrackingModeUntracked;
    unsafe { m.newBufferWithLength_options_offset(h.size as usize, opts, h.pad as usize) }
}

fn diff_regions(st: &mut St) {
    let t = std::time::Instant::now();
    const PAGE: usize = 4096;
    let mut out: Vec<(u64, usize, usize)> = Vec::new();
    st.regions.retain(|r| r.alive.alive());
    let mut recs: Vec<(u64, u64, Vec<u8>)> = Vec::new();
    for r in st.regions.iter_mut() {
        let cur = unsafe { std::slice::from_raw_parts(r.ptr as *const u8, r.len) };
        out.clear();
        let mut off = 0;
        while off < r.len {
            let end = (off + PAGE).min(r.len);
            if cur[off..end] != r.shadow[off..end] {
                match out.last_mut() {
                    Some(last) if last.2 == off => last.2 = end,
                    _ => out.push((r.seq, off, end)),
                }
            }
            off = end;
        }
        for &(seq, a, b) in &out {
            r.shadow[a..b].copy_from_slice(&cur[a..b]);
            recs.push((seq, a as u64, cur[a..b].to_vec()));
        }
    }
    for (seq, off, bytes) in recs {
        st.mem_bytes += bytes.len() as u64;
        st.record(K_MEM, 0, &[&seq.to_le_bytes(), &off.to_le_bytes(), &bytes]);
    }
    st.diff_secs += t.elapsed().as_secs_f64();
}

// ---------------------------------------------------------------------------------------------- snapshot

/// Copies private memory to a shared staging buffer on its own queue, in batches.
pub struct Stager {
    pub device: Arc<Device>,
    queue: Retained<ProtocolObject<dyn MTL4CommandQueue>>,
    alloc: Retained<ProtocolObject<dyn MTL4CommandAllocator>>,
    event: Retained<ProtocolObject<dyn MTLSharedEvent>>,
    value: u64,
    pub staging: Retained<ProtocolObject<dyn MTLBuffer>>,
    pub used: usize,
    cb: Option<Retained<ProtocolObject<dyn MTL4CommandBuffer>>>,
    enc: Option<Retained<ProtocolObject<dyn MTL4ComputeCommandEncoder>>>,
}

pub const STAGING: usize = 256 << 20;

impl Stager {
    pub fn new(device: &Arc<Device>) -> Option<Stager> {
        let queue = device.mtl.newMTL4CommandQueue()?;
        queue.addResidencySet(&device.residency);
        let staging = device.mtl.newBufferWithLength_options(STAGING, MTLResourceOptions::StorageModeShared)?;
        device.add_resident(ProtocolObject::from_ref(&*staging));
        Some(Stager { device: device.clone(), queue, alloc: device.mtl.newCommandAllocator()?, event: crate::evcount::shared_event(&device.mtl)?, value: 0, staging, used: 0, cb: None, enc: None })
    }

    pub fn encoder(&mut self) -> &ProtocolObject<dyn MTL4ComputeCommandEncoder> {
        if self.enc.is_none() {
            // Also runs the clears of new textures, which must not land on contents copied in here.
            crate::texinit::finish(&self.device);
            let cb = self.device.mtl.newCommandBuffer().expect("command buffer");
            cb.beginCommandBufferWithAllocator(&self.alloc);
            let enc = cb.computeCommandEncoder().expect("compute encoder");
            self.cb = Some(cb);
            self.enc = Some(enc);
        }
        self.enc.as_ref().unwrap()
    }

    /// Runs what was encoded and waits for it.
    pub fn flush(&mut self) -> bool {
        let (Some(enc), Some(cb)) = (self.enc.take(), self.cb.take()) else { return true };
        enc.endEncoding();
        cb.endCommandBuffer();
        let mut ptr = std::ptr::NonNull::from(&*cb);
        unsafe { self.queue.commit_count(std::ptr::NonNull::from(&mut ptr), 1) };
        self.value += 1;
        self.queue.signalEvent_value(ProtocolObject::from_ref(&*self.event), self.value);
        let ok = self.event.waitUntilSignaledValue_timeoutMS(self.value, 60_000);
        self.alloc.reset();
        ok
    }

    pub fn bytes(&self, off: usize, len: usize) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut((self.staging.contents().as_ptr() as *mut u8).add(off), len) }
    }
}

enum Pending {
    Raw { kind: u32, seq: u64, off: u64, at: usize, len: usize },
    Tex { hdr: TexHeader, at: usize, len: usize },
}

fn flush_pending(st: &mut St, sg: &mut Stager, pending: &mut Vec<Pending>) {
    if !sg.flush() {
        eprintln!("m4dx: capture: snapshot copy timed out");
    }
    for p in pending.drain(..) {
        match p {
            Pending::Raw { kind, seq, off, at, len } => {
                let b = sg.bytes(at, len);
                st.snapshot_bytes += len as u64;
                st.record(K_SNAP, kind, &[&seq.to_le_bytes(), &off.to_le_bytes(), b]);
            }
            Pending::Tex { hdr, at, len } => {
                let b = sg.bytes(at, len);
                st.snapshot_bytes += len as u64;
                let hb = unsafe { std::slice::from_raw_parts(&hdr as *const TexHeader as *const u8, size_of::<TexHeader>()) };
                st.record(K_TEX, 0, &[hb, b]);
            }
        }
    }
    sg.used = 0;
}

/// Raw copy of bytes `start..len` of a private buffer, in staging-sized pieces.
#[allow(clippy::too_many_arguments)]
fn stage_buffer(st: &mut St, sg: &mut Stager, pending: &mut Vec<Pending>, kind: u32, seq: u64, buf: &ProtocolObject<dyn MTLBuffer>, start: usize, len: usize) {
    let mut off = start;
    while off < len {
        if sg.used >= STAGING {
            flush_pending(st, sg, pending);
        }
        let n = (len - off).min(STAGING - sg.used);
        let at = sg.used;
        let staging = sg.staging.clone();
        unsafe { sg.encoder().copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(buf, off, &staging, at, n) };
        pending.push(Pending::Raw { kind, seq, off: off as u64, at, len: n });
        sg.used += n.next_multiple_of(256);
        off += n;
    }
}

fn stage_texture(st: &mut St, sg: &mut Stager, pending: &mut Vec<Pending>, seq: u64, index: u32, t: &Texture) {
    let f = t.mtl.pixelFormat();
    if t.mtl.sampleCount() > 1 {
        if st.warned_msaa < 5 {
            eprintln!("m4dx: capture: MSAA texture contents not captured ({}x{})", t.width, t.height);
        }
        st.warned_msaa += 1;
        return;
    }
    let ty = t.mtl.textureType();
    let slices = t.mtl.arrayLength() as u32 * if matches!(ty, MTLTextureType::TypeCube | MTLTextureType::TypeCubeArray) { 6 } else { 1 };
    let depth = t.mtl.depth() as u32;
    let height = t.mtl.height() as u32;
    let Some(subs) = subresources(f, t.mtl.width() as u32, height, depth, t.mtl.mipmapLevelCount() as u32, slices) else {
        eprintln!("m4dx: capture: texture format {f:?} not captured");
        return;
    };
    for [mip, slice, plane, w, h, d, bpr, bpi] in subs {
        let len = bpi as usize * d as usize;
        if len > STAGING {
            eprintln!("m4dx: capture: subresource too large ({len} bytes), skipped");
            continue;
        }
        if sg.used + len > STAGING {
            flush_pending(st, sg, pending);
        }
        let at = sg.used;
        let staging = sg.staging.clone();
        unsafe {
            sg.encoder().copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage_options(
                &t.mtl,
                slice as _,
                mip as _,
                MTLOrigin { x: 0, y: 0, z: 0 },
                MTLSize { width: w as _, height: h as _, depth: d as _ },
                &staging,
                at,
                bpr as _,
                bpi as _,
                plane_option(f, plane),
            )
        };
        let hdr = TexHeader { seq, index, mip, slice, plane, w, h, d, bpr, bpi, pad: 0 };
        pending.push(Pending::Tex { hdr, at, len });
        sg.used += len.next_multiple_of(256);
    }
}

fn begin_window(st: &mut St) {
    let t = std::time::Instant::now();
    if let Err(e) = std::fs::create_dir_all(st.dir.join("live")) {
        eprintln!("m4dx: capture: {}: {e}; capture off", st.dir.display());
        PHASE.store(2, Ordering::Release);
        return;
    }
    let file = match std::fs::File::create(st.dir.join("capture.bin")) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("m4dx: capture: {e}; capture off");
            PHASE.store(2, Ordering::Release);
            return;
        }
    };
    st.out = Some(std::io::BufWriter::with_capacity(8 << 20, file));
    let mut hdr = Vec::new();
    hdr.extend_from_slice(MAGIC);
    hdr.extend_from_slice(&wire::M4DX_WIRE_VERSION.to_le_bytes());
    hdr.extend_from_slice(&0u32.to_le_bytes());
    if let Some(o) = st.out.as_mut() {
        let _ = o.write_all(&hdr);
    }

    // Every live record and the records they depend on, in creation order.
    let mut recs: HashMap<u64, Arc<Rec>> = HashMap::new();
    let mut stack: Vec<Arc<Rec>> = st.live.values().cloned().collect();
    while let Some(r) = stack.pop() {
        if recs.contains_key(&r.seq) {
            continue;
        }
        stack.extend(r._deps.iter().cloned());
        recs.insert(r.seq, r);
    }
    let mut recs: Vec<Arc<Rec>> = recs.into_values().collect();
    recs.sort_by_key(|r| r.seq);

    // Drain the GPU: contents and fence values must be final.
    for r in &recs {
        if let Obj::Queue(q) = &r.obj {
            if let Some(q) = q.upgrade() {
                let s = q.lock();
                if !q.wait_idle(&s) {
                    eprintln!("m4dx: capture: a queue didn't go idle in 5 s");
                }
            }
        }
    }
    for r in &recs {
        st.record(K_CALL, r.call, &[&r.payload]);
    }
    let device = recs.iter().find_map(|r| if let Obj::Device(d) = &r.obj { d.upgrade() } else { None });
    let Some(device) = device else {
        eprintln!("m4dx: capture: no live device; capture off");
        PHASE.store(2, Ordering::Release);
        return;
    };
    let Some(mut sg) = Stager::new(&device) else {
        eprintln!("m4dx: capture: no staging buffer; capture off");
        PHASE.store(2, Ordering::Release);
        return;
    };
    let mut pending = Vec::new();
    for r in &recs {
        match &r.obj {
            Obj::Fence(f) => {
                if let Some(f) = f.upgrade() {
                    let v = f.event().signaledValue();
                    st.record(K_FENCE, 0, &[&r.seq.to_le_bytes(), &v.to_le_bytes()]);
                }
            }
            Obj::Heap(h) => {
                let Some(h) = h.upgrade() else { continue };
                if h.host != 0 || h.kind != wire::M4DX_HEAP_DEFAULT {
                    if let Some(mut reg) = heap_region(&h, r.seq) {
                        let cur = unsafe { std::slice::from_raw_parts(reg.ptr as *const u8, reg.len) };
                        reg.shadow = cur.to_vec();
                        st.snapshot_bytes += reg.len as u64;
                        st.record(K_SNAP, h.kind, &[&r.seq.to_le_bytes(), &0u64.to_le_bytes(), cur]);
                        st.regions.push(reg);
                    }
                } else if h.kind == wire::M4DX_HEAP_DEFAULT {
                    if let Some(alias) = heap_alias(&h) {
                        // Only memory a live resource covers: what is left in the gaps belongs to released ones.
                        let used = h.used_ranges(1 << 20);
                        st.unused_bytes += h.size - used.iter().map(|(a, b)| b - a).sum::<u64>();
                        for (a, b) in used {
                            stage_buffer(st, &mut sg, &mut pending, h.kind, r.seq, &alias, a as usize, b as usize);
                        }
                        flush_pending(st, &mut sg, &mut pending); // the alias dies here
                    }
                }
            }
            Obj::Buffer(b, kind) => {
                let Some(b) = b.upgrade() else { continue };
                let len = b.mtl.length();
                // Readback heaps too: custom write-back heaps are READBACK, and the CPU may fill them.
                if *kind != wire::M4DX_HEAP_DEFAULT {
                    let cur = unsafe { std::slice::from_raw_parts(b.cpu_ptr as *const u8, len) };
                    st.snapshot_bytes += len as u64;
                    st.record(K_SNAP, *kind, &[&r.seq.to_le_bytes(), &0u64.to_le_bytes(), cur]);
                    st.regions.push(Region { seq: r.seq, ptr: b.cpu_ptr as *mut u8, len, shadow: cur.to_vec(), alive: RegionOwner::Buffer(Arc::downgrade(&b)), _alias: None });
                } else {
                    stage_buffer(st, &mut sg, &mut pending, *kind, r.seq, &b.mtl, 0, len);
                }
            }
            Obj::Texture(t) => {
                if let Some(t) = t.upgrade() {
                    stage_texture(st, &mut sg, &mut pending, r.seq, TEX_SELF, &t);
                }
            }
            Obj::Swapchain(s) => {
                if let Some(s) = s.upgrade() {
                    let bbs = s.back_buffers.lock().unwrap().clone();
                    for (i, bb) in bbs.iter().enumerate() {
                        let id = bb.mtl.gpuResourceID().to_raw();
                        st.record(K_BBID, 0, &[&r.seq.to_le_bytes(), &(i as u64).to_le_bytes(), &id.to_le_bytes()]);
                        stage_texture(st, &mut sg, &mut pending, r.seq, i as u32, bb);
                    }
                }
            }
            _ => {}
        }
    }
    flush_pending(st, &mut sg, &mut pending);
    device.remove_resident(ProtocolObject::from_ref(&*sg.staging));
    st.record(K_MARK, MARK_WINDOW, &[&st.presents.to_le_bytes()]);
    st.snapshot_secs = t.elapsed().as_secs_f64();
    st.t_start = Some(std::time::Instant::now());
    eprintln!(
        "m4dx: capture: window starts after present {} ({} objects, {:.1} MiB of contents, {} CPU regions, {:.1} s)",
        st.presents,
        recs.len(),
        st.snapshot_bytes as f64 / 1048576.0,
        st.regions.len(),
        st.snapshot_secs
    );
    PHASE.store(1, Ordering::Release);
}

fn end_window(st: &mut St) {
    st.record(K_MARK, MARK_END, &[&st.window_frames.to_le_bytes()]);
    if let Some(mut o) = st.out.take() {
        let _ = o.flush();
    }
    let secs = st.t_start.map_or(0.0, |t| t.elapsed().as_secs_f64());
    let env: Vec<String> = std::env::vars().filter(|(k, _)| k.starts_with("M4DX_")).map(|(k, v)| format!("{:?}: {:?}", k, v)).collect();
    let meta = format!(
        "{{\n  \"format\": \"M4DXCAP1\",\n  \"wire_version\": {},\n  \"build_id\": {:?},\n  \"start_present\": {},\n  \"frames\": {},\n  \"calls\": {},\n  \"bytes\": {},\n  \"snapshot_bytes\": {},\n  \"heap_bytes_unused\": {},\n  \"snapshot_secs\": {:.2},\n  \"window_mem_bytes\": {},\n  \"window_secs\": {:.2},\n  \"diff_secs\": {:.2},\n  \"cpu_regions\": {},\n  \"msaa_not_captured\": {},\n  \"tex_usage_narrow\": {},\n  \"rt_compress\": {},\n  \"env\": {{ {} }}\n}}\n",
        wire::M4DX_WIRE_VERSION,
        crate::BUILD_ID,
        st.presents,
        st.window_frames,
        st.calls,
        st.written,
        st.snapshot_bytes,
        st.unused_bytes,
        st.snapshot_secs,
        st.mem_bytes,
        secs,
        st.diff_secs,
        st.regions.len(),
        st.warned_msaa,
        crate::formats::tex_usage_narrow(),
        if crate::rtc::on() { crate::rtc::mode() } else { 0 },
        env.join(", ")
    );
    let _ = std::fs::write(st.dir.join("meta.json"), meta);
    eprintln!(
        "m4dx: capture done: {} frames, {} calls, {:.1} MiB ({:.1} MiB of upload writes, diffing {:.1} s of {:.1} s)",
        st.window_frames,
        st.calls,
        st.written as f64 / 1048576.0,
        st.mem_bytes as f64 / 1048576.0,
        st.diff_secs,
        secs
    );
    st.live.clear();
    st.regions.clear();
    PHASE.store(2, Ordering::Release);
}
