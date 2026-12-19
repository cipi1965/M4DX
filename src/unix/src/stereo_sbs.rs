// SPDX-License-Identifier: LGPL-3.0-or-later
//! `M4DX_STEREO=sbs`, "real 3D" (research/stereo.md, step 3): every camera pass rendered for both eyes.
//!
//! The left eye is the game's own frame, untouched. The right eye is a second run of each
//! ExecuteCommandLists, encoded right after the first one, in which:
//! - every camera-sized texture (same aspect as the eye, a render target or UAV) is replaced by its
//!   twin: a texture of the same shape that only the right eye uses (`Twin`). Render-target and
//!   depth attachments, copies, clears, resolves and barriers name the twin; descriptors reach it
//!   through a twin of the shader-visible descriptor heap, rewritten on the GPU before the run
//!   (`remap`: each texture or view resource ID of a twinned texture becomes the twin's). Temporal
//!   passes thereby keep one history per eye.
//! - graphics pipelines drawing into a twin get a variant whose vertex shader shifts clip-space x by
//!   the eye's disparity (dxilconv::rw::STEREO_SHIFT: x += w * K * clamp(1 - zpd / w, -pop, 1), 0 where
//!   w == 1, i.e. full-screen and 2D draws). Other clip-position outputs of the shader (the previous
//!   frame's, which TAA and motion blur subtract from the current one for velocity) get the same shift
//!   with their own w (rw::STEREO_PREV, #302; `M4DX_STEREO_PREV_SHIFT=0` turns that off). Variants are
//!   compiled on background threads; until one is ready, its draws use the original pipeline (no
//!   parallax for them).
//! - passes that write no twin (shadow maps, other non-camera targets) are left out: their result is
//!   the same for both eyes and the left run made it. Queries are left out too. Once a camera pass was
//!   seen, every colour target gets a twin whatever its size (`twin_post`: the right eye runs after the
//!   left one's whole submission, so shared intermediates would hold later or aliased data). Compute
//!   dispatches after the frame's first camera pass run again (they may write twins through
//!   descriptors); those before it (simulation, skinning, culling) don't (`pre_dispatch`). Lists that
//!   name no twin at all are left out.
//! - the back buffer has a twin too: the present pass shows it in the right half.
//!
//! Nothing here runs with the flag off: every entry point is behind `active()` (one relaxed load) or
//! `enabled()` (a cached mode check, at resource creation).
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::*;

use crate::device::{Buffer, Device, Mtl, Texture, View};
use crate::handles::{self, Object};
use crate::wire;

/// `M4DX_STEREO=sbs` (resource creation hooks: textures, views, pipelines are noted from the start).
pub fn enabled() -> bool {
    crate::stereo::mode() == crate::stereo::Mode::Sbs
}

/// sbs is on and the output is two eyes wide (per ExecuteCommandLists and present: one relaxed load
/// when off).
#[inline]
pub fn active() -> bool {
    crate::stereo::eyes() == 2 && enabled()
}

/// The shared disparity model (`stereo::model`) as the rewrite's {K, zpd, pop, knee}, K in NDC for the right eye
/// (the left eye is the game's camera).
pub fn params() -> [f32; 4] {
    static P: OnceLock<[f32; 4]> = OnceLock::new();
    *P.get_or_init(|| {
        let m = crate::stereo::model();
        // zpd is in metres (the model's unit); the rewrite compares it with the vertex's clip w, in the game's view units:
        // M4DX_STEREO_UNIT_CM (centimetres per view unit, 100 by default) converts. UE's units are centimetres
        // (M4DX_STEREO_UNIT_CM=1): with metres assumed there, every vertex got the far-plane shift (a flat image).
        // Depth-relative when the model is and dxilconv can (unit-free): zpd < 0 = -(multiple of the near plane), from
        // the vertex's clip z; pop < 0 flags standard (not reversed) depth, M4DX_STEREO_DEPTH_REVERSED=0.
        let standard = std::env::var("M4DX_STEREO_DEPTH_REVERSED").is_ok_and(|v| v.trim() == "0");
        let p = match m.zpd_near {
            Some(z) if crate::dxilconv::has_stereo_rel() => [2.0 * m.max_disp, -z, if standard { -m.pop } else { m.pop }, m.knee],
            _ => [2.0 * m.max_disp, m.zpd * (100.0 / crate::stereo_near::unit_cm()) as f32, m.pop, m.knee],
        };
        if p[1] < 0.0 {
            eprintln!("m4dx: stereo sbs: right eye clip x += w * {:.4} * clamp(1 - {} * near / w, -{}, 1) (knee {}; near / w from clip z)", p[0], -p[1], p[2].abs(), p[3]);
        } else {
            eprintln!("m4dx: stereo sbs: right eye clip x += w * {:.4} * clamp(1 - {} / w, -{}, 1) (knee {})", p[0], p[1], p[2], p[3]);
        }
        p
    })
}

struct Twin {
    handle: u64,
    tex: Arc<Texture>,
    /// The game's texture (M4DX_STEREO_COMPARE_TWINS dumps both).
    orig: std::sync::Weak<Texture>,
}

struct ViewSrc {
    tex: usize,
    fmt: u32,
    first_mip: u32,
    mip_count: u32,
    first_slice: u32,
    slice_count: u32,
    view_type: u32,
    swizzle: u32,
    twin: Option<Arc<View>>,
}

struct HeapTwin {
    start: u64,
    end: u64,
    twin: Arc<Buffer>,
}

enum Variant {
    Pending,
    Ready(u64),
    Failed,
}

/// What a graphics pipeline was created from (its right-eye variant is made from the same).
pub struct PsoSrc {
    device: Arc<Device>,
    p: wire::m4dx_pipeline_create_graphics_params,
    code: [Vec<u8>; 5],
    input: Vec<wire::m4dx_input_element>,
    so: Vec<wire::m4dx_so_entry>,
    rootsig: Option<Arc<crate::pipeline::RootSig>>,
}
unsafe impl Send for PsoSrc {}
unsafe impl Sync for PsoSrc {}

#[derive(Default)]
struct State {
    /// Texture (Arc pointer) -> its twin, or None when it has none (decided once).
    twins: HashMap<usize, Option<Twin>>,
    /// Twins made since the last `extend`: filled with their texture's content before the right eye uses them, so a
    /// twin the right eye reads before writing (or never writes) holds the left eye's data, not uninitialised memory
    /// (Satisfactory: NaN in bloom twins turned the right eye green). `M4DX_STEREO_TWIN_INIT=0` turns it off.
    fresh: Vec<(Arc<Texture>, Arc<Texture>)>,
    /// A camera pass (twinned depth) went into a right stream: from then on, passes into shared colour targets run again in
    /// the right eye (`rerun_shared`). Not reset per frame: engines submit lists from several threads, and a frame's
    /// post-processing list can reach `extend` before its camera list (Satisfactory: one-frame green bloom flashes).
    camera_seen: bool,
    /// A camera pass went into a right stream since the last present: compute dispatches before it (simulation,
    /// skinning, culling) run once (`pre_dispatch`).
    frame_camera: bool,
    /// Pipelines the right eye has drawn with (their variant jobs go first).
    drawn: std::collections::HashSet<u64>,
    /// Texture and view resource IDs -> the twin's.
    ids: HashMap<u64, u64>,
    ids_dirty: bool,
    views: HashMap<u64, ViewSrc>,
    views_of: HashMap<usize, Vec<u64>>,
    heaps: Vec<HeapTwin>,
    srcs: HashMap<u64, Arc<PsoSrc>>,
    variants: HashMap<u64, Variant>,
    /// The sorted (id, twin id) table the remap kernel reads, and older ones kept until the GPU is
    /// surely done with them.
    map: Option<(Arc<Buffer>, u32)>,
    old_maps: std::collections::VecDeque<Arc<Buffer>>,
    /// Camera sizes for the aspect test: the eye (what the game was told) and the depth targets of
    /// passes with many draws that aren't square (the game's render size, which may differ from the
    /// window's aspect: HZD letterboxes a 16:10 render into the window).
    aspects: Vec<(u32, u32)>,
    eye: (u32, u32),
}

fn state() -> &'static Mutex<State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(Default::default)
}

static EYE_W: AtomicU32 = AtomicU32::new(0);
static EYE_H: AtomicU32 = AtomicU32::new(0);

/// The eye size the game sees (stereo::set_output).
pub fn set_eye(w: u32, h: u32) {
    EYE_W.store(w, Ordering::Relaxed);
    EYE_H.store(h, Ordering::Relaxed);
}

fn same_aspect(w: u32, h: u32, a: (u32, u32)) -> bool {
    let (ew, eh) = a;
    ew != 0 && eh != 0 && (w as i64 * eh as i64 - h as i64 * ew as i64).abs() <= (ew + eh) as i64
}

/// How `twin_handle` may make a twin.
#[derive(Clone, Copy, PartialEq)]
enum Make {
    /// Only look up an existing one.
    No,
    /// A render target or UAV of a camera aspect.
    Target,
    /// Any texture of a camera aspect (destination of a copy or resolve from a twin).
    Any,
    /// A colour target or cleared RTV once a camera pass was seen (`twin_post`): any size or aspect.
    Post,
}

/// Camera-sized: a 2D texture of a camera aspect (within a pixel of rounding), at least 32x32 (smaller
/// pyramid levels and 1x1 exposure textures stay shared), private, and with `Make::Target` a render
/// target or UAV.
fn eligible(t: &Texture, aspects: &[(u32, u32)], make: Make) -> bool {
    if make == Make::Post {
        return t.array == 1
            && t.depth == 1
            && matches!(t.ty, MTLTextureType::Type2D | MTLTextureType::Type2DMultisample)
            && t.mtl.usage().contains(MTLTextureUsage::RenderTarget)
            && t.mtl.storageMode() != MTLStorageMode::Shared;
    }
    if t.width < 32 || t.height < 32 || t.array != 1 || t.depth != 1 {
        return false;
    }
    if !matches!(t.ty, MTLTextureType::Type2D | MTLTextureType::Type2DMultisample) {
        return false;
    }
    let u = t.mtl.usage();
    if make == Make::Target && !u.contains(MTLTextureUsage::RenderTarget) && !u.contains(MTLTextureUsage::ShaderWrite) {
        return false;
    }
    if t.mtl.storageMode() == MTLStorageMode::Shared {
        return false;
    }
    aspects.iter().any(|a| same_aspect(t.width, t.height, *a))
}

pub(crate) fn make_twin(t: &Texture) -> Option<Arc<Texture>> {
    let m = &t.mtl;
    let d = MTLTextureDescriptor::new();
    unsafe {
        d.setTextureType(m.textureType());
        d.setPixelFormat(m.pixelFormat());
        d.setWidth(m.width());
        d.setHeight(m.height());
        d.setDepth(m.depth());
        d.setMipmapLevelCount(m.mipmapLevelCount());
        d.setArrayLength(m.arrayLength());
        d.setSampleCount(m.sampleCount());
    }
    d.setUsage(m.usage());
    d.setStorageMode(MTLStorageMode::Private);
    let tex = t.device.mtl.newTextureWithDescriptor(&d)?;
    t.device.add_resident(ProtocolObject::from_ref(&*tex));
    Some(Arc::new(Texture {
        device: t.device.clone(),
        mtl: Mtl(tex),
        dxgi_format: t.dxgi_format,
        width: t.width,
        height: t.height,
        mips: t.mips,
        array: t.array,
        depth: t.depth,
        ty: t.ty,
        heap: None,
        rt_views: Default::default(),
        rtc: None,
    }))
}

/// `M4DX_STEREO_RERUN_SHARED=0` turns off the right-eye rerun of passes into shared colour targets after the camera.
/// Why it is on: the right eye runs after the whole ExecuteCommandLists, so a shared intermediate (UE's bloom blur
/// targets, whose aspect isn't the camera's) holds whatever was last written there, often another texture aliased on the
/// same memory (Satisfactory: inf in R and B -> green right eye, popping sky).
/// `M4DX_STEREO_TWIN_POST=0`: colour targets after the camera keep the camera-size rule. Why it is on: the right eye runs
/// after the left one's whole submission, so a shared intermediate (bloom blur targets, cloud and sky buffers, UI layers:
/// sizes that aren't the camera's) holds the left eye's later writes or another texture aliased on the same memory by
/// the time the right eye reads it (Satisfactory: green right eye, one-frame ghosts and flashes in its sky). Twins are
/// separate allocations: the right eye's post-processing chain then has its own copy of every target.
fn twin_post() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_STEREO_TWIN_POST").map_or(true, |v| v != "0"))
}

/// `M4DX_STEREO_PRE_DISPATCH=1`: the right eye also runs the dispatches that come before the frame's first camera pass.
/// Off by default: those are camera-independent (GPU particle simulation, skinning, culling), and running them twice
/// advances a simulation twice per frame (Satisfactory: one-frame particle flashes in the right eye).
fn pre_dispatch() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_STEREO_PRE_DISPATCH").is_ok_and(|v| v == "1"))
}

/// Each right-eye list runs right after its own list (`M4DX_STEREO_INTERLEAVE=0`: after the whole submission, as before).
/// Appended at the end, the right eye read shared buffers and textures in their end-of-submission state: Satisfactory's
/// instanced foliage came out black (instance lists that later culling rewrote), and aliased transient memory gave
/// one-frame flashes (popscan 10 s still clip: 6-17 major events -> 0).
fn interleave() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_STEREO_INTERLEAVE").map_or(true, |v| v != "0"))
}

fn rerun_shared() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_STEREO_RERUN_SHARED").map_or(true, |v| v != "0"))
}

fn twin_init() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_STEREO_TWIN_INIT").map_or(true, |v| v != "0"))
}

static TWIN_BYTES: AtomicU64 = AtomicU64::new(0);

impl State {
    /// The twin handle of texture handle `h`, made on first use when the texture is camera-sized.
    fn twin_handle(&mut self, h: u64, make: Make) -> Option<u64> {
        let Some(Object::Texture(t)) = (unsafe { handles::get(h) }) else { return None };
        let key = Arc::as_ptr(t) as usize;
        match self.twins.get(&key) {
            Some(Some(w)) => return Some(w.handle),
            Some(None) if !matches!(make, Make::Any | Make::Post) => return None,
            _ => {}
        }
        if make == Make::No {
            return None;
        }
        let t = t.clone();
        let tw = if eligible(&t, &self.aspects, make) { make_twin(&t) } else { None };
        let Some(tw) = tw else {
            if std::env::var_os("M4DX_STEREO_LOG").is_some() && t.width >= 256 {
                eprintln!("m4dx: stereo sbs: shared {}x{}x{} f{} ty {:?} usage {:?}", t.width, t.height, t.array, t.dxgi_format, t.ty, t.mtl.usage());
            }
            self.twins.insert(key, None);
            return None;
        };
        let bytes = MTLAllocation::allocatedSize(&*tw.mtl.0) as u64;
        let total = TWIN_BYTES.fetch_add(bytes, Ordering::Relaxed) + bytes;
        if std::env::var_os("M4DX_STEREO_LOG").is_some() {
            eprintln!("m4dx: stereo sbs: twin of {}x{} f{} ({} MB twins)", t.width, t.height, t.dxgi_format, total >> 20);
        }
        self.ids.insert(t.mtl.gpuResourceID().to_raw(), tw.mtl.gpuResourceID().to_raw());
        for id in self.views_of.get(&key).cloned().unwrap_or_default() {
            self.twin_view(id, &tw);
        }
        self.ids_dirty = true;
        let handle = handles::into_handle(Object::Texture(tw.clone()));
        if t.mtl.sampleCount() == 1 && twin_init() {
            self.fresh.push((t.clone(), tw.clone()));
        }
        self.twins.insert(key, Some(Twin { handle, tex: tw, orig: Arc::downgrade(&t) }));
        Some(handle)
    }

    fn twin_view(&mut self, id: u64, tw: &Arc<Texture>) {
        let Some(v) = self.views.get_mut(&id) else { return };
        if v.twin.is_some() {
            return;
        }
        if let Some(tv) = View::create(tw, v.fmt, v.first_mip, v.mip_count, v.first_slice, v.slice_count, v.view_type, v.swizzle) {
            self.ids.insert(id, tv.mtl.gpuResourceID().to_raw());
            v.twin = Some(Arc::new(tv));
            self.ids_dirty = true;
        }
    }

    /// The twin of the shader-visible heap at `va` (its start), made on first use.
    fn heap_twin(&mut self, va: u64) -> Option<u64> {
        if va == 0 {
            return None;
        }
        if let Some(h) = self.heaps.iter().find(|h| h.start == va) {
            return Some(h.twin.gpu_va);
        }
        let (handle, start, end, _cpu) = crate::uavres::buffer_range(va)?;
        if start != va {
            return None;
        }
        let b = unsafe { handles::buffer(handle) }?;
        let twin = Arc::new(Buffer::create(&b.device, end - start, wire::M4DX_HEAP_DEFAULT)?);
        eprintln!("m4dx: stereo sbs: descriptor heap {:#x} ({} descriptors) has a right-eye twin", va, (end - start) / 24);
        let v = twin.gpu_va;
        self.heaps.push(HeapTwin { start, end, twin });
        Some(v)
    }

    fn table_va(&self, va: u64) -> u64 {
        for h in &self.heaps {
            if va >= h.start && va < h.end {
                return h.twin.gpu_va + (va - h.start);
            }
        }
        va
    }

    /// The right-eye variant of graphics pipeline `h` if it is ready (queued for compilation on first use).
    fn variant(&mut self, h: u64) -> u64 {
        match self.variants.get(&h) {
            Some(Variant::Ready(v)) => return *v,
            Some(Variant::Pending) => {
                // Queued eagerly and drawn now: to the front of the queue (once).
                if self.drawn.insert(h) {
                    let mut q = compile_queue().lock().unwrap();
                    if let Some(i) = q.iter().position(|(j, _)| *j == h) {
                        if let Some(job) = q.remove(i) {
                            q.push_front(job);
                        }
                    }
                }
                return h;
            }
            Some(_) => return h,
            None => {}
        }
        self.drawn.insert(h);
        let Some(src) = self.srcs.get(&h).cloned() else {
            // Not a graphics pipeline we know (or a compute one): as it is.
            self.variants.insert(h, Variant::Failed);
            return h;
        };
        // M4DX_STEREO_SYNC=1 (replays, tests): compiled here, so every draw has its variant at once.
        if sync_variants() {
            let v = match make_variant(&src) {
                Ok(v) => Variant::Ready(v),
                Err(e) => {
                    eprintln!("m4dx: stereo sbs: right-eye pipeline failed ({e})");
                    Variant::Failed
                }
            };
            let r = if let Variant::Ready(v) = v { v } else { h };
            self.variants.insert(h, v);
            return r;
        }
        self.variants.insert(h, Variant::Pending);
        compile_queue().lock().unwrap().push_back((h, src));
        compile_cv().notify_one();
        h
    }
}

// ---- right-eye pipeline variants (background threads) ----------------------------------------------

fn sync_variants() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_STEREO_SYNC").is_ok_and(|v| v == "1"))
}

type Job = (u64, Arc<PsoSrc>);

fn compile_queue() -> &'static Mutex<std::collections::VecDeque<Job>> {
    static Q: OnceLock<Mutex<std::collections::VecDeque<Job>>> = OnceLock::new();
    Q.get_or_init(|| {
        let n = std::env::var("M4DX_STEREO_THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or(4usize).max(1);
        for _ in 0..n {
            std::thread::spawn(compile_thread);
        }
        Default::default()
    })
}

fn compile_cv() -> &'static std::sync::Condvar {
    static C: OnceLock<std::sync::Condvar> = OnceLock::new();
    C.get_or_init(Default::default)
}

static VARIANTS_READY: AtomicU32 = AtomicU32::new(0);
static VARIANTS_FAILED: AtomicU32 = AtomicU32::new(0);

fn compile_thread() {
    loop {
        let (h, src) = {
            let mut q = compile_queue().lock().unwrap();
            loop {
                if let Some(j) = q.pop_front() {
                    break j;
                }
                q = compile_cv().wait(q).unwrap();
            }
        };
        let r = make_variant(&src);
        let mut st = state().lock().unwrap();
        // The original may have been released (and its handle reused) meanwhile.
        if !st.srcs.get(&h).is_some_and(|s| Arc::ptr_eq(s, &src)) {
            if let Ok(v) = r {
                drop(st);
                unsafe { handles::release_now(v) };
            }
            continue;
        }
        match r {
            Ok(v) => {
                st.variants.insert(h, Variant::Ready(v));
                let n = VARIANTS_READY.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_power_of_two() {
                    eprintln!("m4dx: stereo sbs: {n} right-eye pipelines ready");
                }
            }
            Err(e) => {
                let n = VARIANTS_FAILED.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_power_of_two() {
                    eprintln!("m4dx: stereo sbs: {n} right-eye pipelines failed, latest: {e} (such draws show no parallax)");
                }
                st.variants.insert(h, Variant::Failed);
            }
        }
    }
}

fn make_variant(s: &PsoSrc) -> Result<u64, String> {
    if !s.code[2].is_empty() || !s.code[3].is_empty() || !s.so.is_empty() {
        return Err("GS/tessellation/stream output not handled yet".into());
    }
    let mut p = s.p;
    let set = |v: &Vec<u8>| if v.is_empty() { (0, 0) } else { (v.as_ptr() as u64, v.len() as u64) };
    (p.vs, p.vs_size) = set(&s.code[0]);
    (p.ps, p.ps_size) = set(&s.code[1]);
    (p.gs, p.gs_size) = (0, 0);
    (p.hs, p.hs_size) = (0, 0);
    (p.ds, p.ds_size) = (0, 0);
    p.input = s.input.as_ptr() as u64;
    p.so_entries = 0;
    p.so_entry_count = 0;
    let pl = crate::pipeline::with_stereo_vs(params(), || crate::pipeline::Pipeline::create(&s.device, &p, s.rootsig.clone()))?;
    Ok(handles::into_handle(Object::Pipeline(Arc::new(pl))))
}

// ---- creation hooks (enabled()) -------------------------------------------------------------------

/// A graphics pipeline was created: keep what it was made from.
pub fn note_pipeline(handle: u64, device: &Arc<Device>, p: &wire::m4dx_pipeline_create_graphics_params, rootsig: Option<Arc<crate::pipeline::RootSig>>) {
    let copy = |ptr: u64, n: u64| if ptr == 0 || n == 0 { Vec::new() } else { unsafe { std::slice::from_raw_parts(ptr as *const u8, n as usize) }.to_vec() };
    let input = if p.input == 0 { Vec::new() } else { unsafe { std::slice::from_raw_parts(p.input as *const wire::m4dx_input_element, p.input_count as usize) }.to_vec() };
    let so = if p.so_entries == 0 { Vec::new() } else { unsafe { std::slice::from_raw_parts(p.so_entries as *const wire::m4dx_so_entry, p.so_entry_count as usize) }.to_vec() };
    let src = PsoSrc {
        device: device.clone(),
        p: *p,
        code: [copy(p.vs, p.vs_size), copy(p.ps, p.ps_size), copy(p.gs, p.gs_size), copy(p.hs, p.hs_size), copy(p.ds, p.ds_size)],
        input,
        so,
        rootsig,
    };
    let src = Arc::new(src);
    let mut st = state().lock().unwrap();
    st.srcs.insert(handle, src.clone());
    // Eager variants (M4DX_STEREO_EAGER=0: only on first draw): depth-tested pipelines are compiled in the background as
    // the game creates them (engines precache PSOs at load), so a depth prepass and its base pass get their variants
    // together. Lazily, one could draw shifted while the other wasn't yet: Satisfactory's base-pass grass then failed
    // its depth-equal test in the right eye (holes in the G-buffer).
    if eager() && !sync_variants() && p.dsv_format != 0 && p.depth_enable != 0 {
        st.variants.insert(handle, Variant::Pending);
        drop(st);
        compile_queue().lock().unwrap().push_back((handle, src));
        compile_cv().notify_one();
    }
}

fn eager() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_STEREO_EAGER").map_or(true, |v| v != "0"))
}

/// A texture view was created (`view_create`, not the whole-texture case).
#[allow(clippy::too_many_arguments)]
pub fn note_view(tex: &Arc<Texture>, id: u64, fmt: u32, first_mip: u32, mip_count: u32, first_slice: u32, slice_count: u32, view_type: u32, swizzle: u32) {
    let key = Arc::as_ptr(tex) as usize;
    let mut st = state().lock().unwrap();
    st.views.insert(id, ViewSrc { tex: key, fmt, first_mip, mip_count, first_slice, slice_count, view_type, swizzle, twin: None });
    st.views_of.entry(key).or_default().push(id);
    let tw = st.twins.get(&key).and_then(|t| t.as_ref().map(|t| t.tex.clone()));
    if let Some(tw) = tw {
        st.twin_view(id, &tw);
    }
}

/// A handle is being released (handles::release_now): drop what belongs to it.
pub fn on_release(h: u64, obj: &Object) {
    let mut free = Vec::new();
    {
        let mut st = state().lock().unwrap();
        match obj {
            Object::Texture(t) => {
                let key = Arc::as_ptr(t) as usize;
                // Also a "no twin" decision: a new texture at the same address is judged afresh.
                if let Some(Some(tw)) = st.twins.remove(&key) {
                    st.ids.remove(&t.mtl.gpuResourceID().to_raw());
                    TWIN_BYTES.fetch_sub(MTLAllocation::allocatedSize(&*tw.tex.mtl.0) as u64, Ordering::Relaxed);
                    free.push(tw.handle);
                    st.ids_dirty = true;
                }
                for id in st.views_of.remove(&key).unwrap_or_default() {
                    st.views.remove(&id);
                    if st.ids.remove(&id).is_some() {
                        st.ids_dirty = true;
                    }
                }
            }
            Object::View(v) => {
                let id = v.mtl.gpuResourceID().to_raw();
                if let Some(src) = st.views.remove(&id) {
                    if let Some(l) = st.views_of.get_mut(&src.tex) {
                        l.retain(|x| *x != id);
                    }
                }
                if st.ids.remove(&id).is_some() {
                    st.ids_dirty = true;
                }
            }
            Object::Pipeline(_) => {
                st.srcs.remove(&h);
                st.drawn.remove(&h);
                if let Some(Variant::Ready(v)) = st.variants.remove(&h) {
                    free.push(v);
                }
            }
            _ => {}
        }
    }
    for f in free {
        unsafe { handles::release_now(f) };
    }
}

/// The right eye's twin of a back buffer (present).
/// Every live (game texture, twin) pair (debug dumps).
pub fn twin_pairs() -> Vec<(Arc<Texture>, Arc<Texture>)> {
    let st = state().lock().unwrap();
    st.twins.values().flatten().filter_map(|w| Some((w.orig.upgrade()?, w.tex.clone()))).collect()
}

pub fn twin_of(t: &Texture) -> Option<Arc<Texture>> {
    let st = state().lock().unwrap();
    st.twins.get(&(t as *const Texture as usize)).and_then(|w| w.as_ref().map(|w| w.tex.clone()))
}

// ---- the right-eye command streams ------------------------------------------------------------------

fn read<T: Copy>(rec: &[u8]) -> Option<T> {
    (rec.len() >= size_of::<T>()).then(|| unsafe { std::ptr::read_unaligned(rec.as_ptr() as *const T) })
}

fn write<T: Copy>(rec: &mut [u8], v: &T) {
    assert!(rec.len() >= size_of::<T>());
    unsafe { std::ptr::write_unaligned(rec.as_mut_ptr() as *mut T, *v) };
}

fn set_pipeline_record(h: u64) -> [u8; 16] {
    let r = wire::m4dx_cmd_set_handle { h: wire::m4dx_cmd_header { op: wire::M4DX_OP_SET_PIPELINE as u16, flags: 0, size: 16 }, handle: h };
    unsafe { std::mem::transmute(r) }
}

/// Per-stream statistics, for the pass list (M4DX_STEREO_LOG).
#[derive(Default, Clone, Copy)]
struct Counts {
    passes_twice: u32,
    passes_once: u32,
    draws_shifted: u32,
    draws_unshifted: u32,
    /// Of `draws_unshifted`: pipelines whose variant failed (not just pending).
    draws_failed: u32,
    dispatches: u32,
}

/// The right-eye stream of one list, or None when it names no twin.
fn right_stream(st: &mut State, mut bytes: &[u8], heaps: &mut Vec<u64>, n: &mut Counts) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len() + 256);
    let mut touched = false;
    // Graphics pipeline the list set, and the one the right stream last set.
    let (mut cur, mut emitted) = (0u64, 0u64);
    let mut pass_twin = false;
    // Only passes with a camera depth target draw 3D geometry; the others (UI, composites, post) keep
    // the original pipelines, so the UI stays flat.
    let mut pass_shift = false;
    // A pass into shared (non-twin) colour targets once a camera pass was seen: run again in the right eye.
    let mut pass_rerun = false;
    let mut pass_counted = false;
    let mut so_bound = false;
    // M4DX_STEREO_PASSES: this frame's pass list (targets of the current pass, list of this stream).
    let mut plog = passlog_on().then(String::new);
    let mut pass_desc = String::new();
    let mut disp_run = 0u32;
    while let Some(h) = read::<wire::m4dx_cmd_header>(bytes) {
        let size = h.size as usize;
        if size < size_of::<wire::m4dx_cmd_header>() || size > bytes.len() {
            return None;
        }
        let mut rec = bytes[..size].to_vec();
        bytes = &bytes[size..];
        let keep = match h.op as u32 {
            wire::M4DX_OP_SET_RENDER_TARGETS => {
                let mut c: wire::m4dx_cmd_set_render_targets = read(&rec)?;
                if plog.is_some() {
                    pass_desc = describe_targets(&c);
                }
                let mut any = false;
                let rt_make = if st.camera_seen && twin_post() { Make::Post } else { Make::Target };
                for i in 0..c.count.min(8) as usize {
                    if let Some(t) = st.twin_handle(c.rt[i].texture, rt_make) {
                        c.rt[i].texture = t;
                        any = true;
                    }
                }
                pass_shift = false;
                if c.has_depth & 1 != 0 {
                    if let Some(t) = st.twin_handle(c.depth.texture, Make::Target) {
                        c.depth.texture = t;
                        any = true;
                        pass_shift = true;
                    }
                }
                pass_twin = any;
                st.camera_seen |= pass_shift;
                st.frame_camera |= pass_shift;
                pass_rerun = !any && st.camera_seen && rerun_shared() && (0..c.count.min(8) as usize).any(|i| c.rt[i].texture != 0);
                pass_counted = false;
                touched |= any;
                write(&mut rec, &c);
                true
            }
            wire::M4DX_OP_SET_PIPELINE => {
                let c: wire::m4dx_cmd_set_handle = read(&rec)?;
                cur = c.handle;
                emitted = c.handle;
                true
            }
            wire::M4DX_OP_DRAW | wire::M4DX_OP_DRAW_INDEXED => {
                if !pass_counted {
                    pass_counted = true;
                    if pass_twin || pass_rerun {
                        n.passes_twice += 1;
                    } else {
                        n.passes_once += 1;
                    }
                    if let Some(l) = plog.as_mut() {
                        if disp_run > 0 {
                            l.push_str(&format!("  dispatch x{disp_run}: both eyes\n"));
                            disp_run = 0;
                        }
                        let what = match (pass_twin, pass_shift) {
                            (true, true) => "both eyes, right eye shifted",
                            (true, false) => "both eyes, flat",
                            _ if pass_rerun => "both eyes, shared target written again",
                            _ => "once (shared target)",
                        };
                        l.push_str(&format!("  pass {pass_desc}: {what}\n"));
                    }
                }
                if !(pass_twin || pass_rerun) || so_bound {
                    false
                } else {
                    let want = if pass_shift { st.variant(cur) } else { cur };
                    if want != cur {
                        n.draws_shifted += 1;
                    } else {
                        n.draws_unshifted += 1;
                        if pass_shift && matches!(st.variants.get(&cur), Some(Variant::Failed)) {
                            n.draws_failed += 1;
                        }
                    }
                    if want != emitted && cur != 0 {
                        out.extend_from_slice(&set_pipeline_record(want));
                        emitted = want;
                    }
                    true
                }
            }
            wire::M4DX_OP_EXECUTE_INDIRECT => {
                let c: wire::m4dx_cmd_execute_indirect = read(&rec)?;
                if c.kind == wire::M4DX_INDIRECT_DISPATCH {
                    if st.frame_camera || pre_dispatch() {
                        n.dispatches += 1;
                        true
                    } else {
                        false
                    }
                } else if !(pass_twin || pass_rerun) || so_bound {
                    false
                } else {
                    let want = if pass_shift { st.variant(cur) } else { cur };
                    if want != emitted && cur != 0 {
                        out.extend_from_slice(&set_pipeline_record(want));
                        emitted = want;
                    }
                    true
                }
            }
            wire::M4DX_OP_DISPATCH => {
                pass_counted = false;
                if st.frame_camera || pre_dispatch() {
                    n.dispatches += 1;
                    disp_run += 1;
                    true
                } else {
                    false
                }
            }
            wire::M4DX_OP_SET_DESCRIPTOR_HEAPS => {
                let mut c: wire::m4dx_cmd_descriptor_heaps = read(&rec)?;
                if let Some(t) = st.heap_twin(c.resource_heap_va) {
                    if !heaps.contains(&c.resource_heap_va) {
                        heaps.push(c.resource_heap_va);
                    }
                    c.resource_heap_va = t;
                    write(&mut rec, &c);
                }
                true
            }
            wire::M4DX_OP_SET_ROOT_TABLE => {
                let mut c: wire::m4dx_cmd_root_address = read(&rec)?;
                c.gpu_va = st.table_va(c.gpu_va);
                write(&mut rec, &c);
                true
            }
            wire::M4DX_OP_CLEAR_RTV => {
                let mut c: wire::m4dx_cmd_clear_rtv = read(&rec)?;
                let make = if st.camera_seen && twin_post() { Make::Post } else { Make::Target };
                match st.twin_handle(c.texture, make) {
                    Some(t) => {
                        c.texture = t;
                        write(&mut rec, &c);
                        touched = true;
                        true
                    }
                    None => false,
                }
            }
            wire::M4DX_OP_CLEAR_DSV => {
                let mut c: wire::m4dx_cmd_clear_dsv = read(&rec)?;
                match st.twin_handle(c.texture, Make::Target) {
                    Some(t) => {
                        c.texture = t;
                        write(&mut rec, &c);
                        touched = true;
                        true
                    }
                    None => false,
                }
            }
            wire::M4DX_OP_CLEAR_UAV => {
                let mut c: wire::m4dx_cmd_clear_uav = read(&rec)?;
                if c.texture == 0 {
                    true
                } else {
                    match st.twin_handle(c.texture, Make::Target) {
                        Some(t) => {
                            c.texture = t;
                            c.view_id = st.ids.get(&c.view_id).copied().unwrap_or(c.view_id);
                            write(&mut rec, &c);
                            touched = true;
                            true
                        }
                        None => false,
                    }
                }
            }
            wire::M4DX_OP_COPY_TEXTURE => {
                let mut c: wire::m4dx_cmd_copy_texture = read(&rec)?;
                let src = st.twin_handle(c.src, Make::No);
                match st.twin_handle(c.dst, if src.is_some() { Make::Any } else { Make::Target }) {
                    Some(t) => {
                        c.dst = t;
                        c.src = src.unwrap_or(c.src);
                        write(&mut rec, &c);
                        touched = true;
                        true
                    }
                    None => false,
                }
            }
            wire::M4DX_OP_COPY_BUFFER_TO_TEXTURE => {
                let mut c: wire::m4dx_cmd_copy_buffer_to_texture = read(&rec)?;
                match st.twin_handle(c.dst, Make::No) {
                    Some(t) => {
                        c.dst = t;
                        write(&mut rec, &c);
                        true
                    }
                    None => false,
                }
            }
            wire::M4DX_OP_COPY_TEXTURE_TO_BUFFER | wire::M4DX_OP_WRITE_QUERY => false,
            wire::M4DX_OP_RESOLVE => {
                let mut c: wire::m4dx_cmd_resolve = read(&rec)?;
                let src = st.twin_handle(c.src, Make::No);
                match st.twin_handle(c.dst, if src.is_some() { Make::Any } else { Make::Target }) {
                    Some(t) => {
                        c.dst = t;
                        c.src = src.unwrap_or(c.src);
                        write(&mut rec, &c);
                        touched = true;
                        true
                    }
                    None => false,
                }
            }
            wire::M4DX_OP_BARRIER => {
                let mut c: wire::m4dx_cmd_barrier = read(&rec)?;
                if c.texture != 0 {
                    if let Some(t) = st.twin_handle(c.texture, Make::Target) {
                        c.texture = t;
                        write(&mut rec, &c);
                        touched = true;
                    }
                }
                true
            }
            wire::M4DX_OP_DISCARD => {
                let mut c: wire::m4dx_cmd_discard = read(&rec)?;
                if let Some(t) = st.twin_handle(c.texture, Make::No) {
                    c.texture = t;
                    write(&mut rec, &c);
                }
                true
            }
            wire::M4DX_OP_SO_SET_TARGETS => {
                let c: wire::m4dx_cmd_so_targets = read(&rec)?;
                so_bound = c.views[..c.count.min(4) as usize].iter().any(|v| v.buffer_va != 0);
                true
            }
            _ => true,
        };
        if keep {
            out.extend_from_slice(&rec);
        }
    }
    if let Some(mut l) = plog {
        if disp_run > 0 {
            l.push_str(&format!("  dispatch x{disp_run}: both eyes\n"));
        }
        let head = if touched { "list (right eye too)" } else { "list (no twin: left eye only)" };
        passlog_push(&format!("{head}\n{l}"));
    }
    touched.then_some(out)
}

fn describe_targets(c: &wire::m4dx_cmd_set_render_targets) -> String {
    let d = |h: u64| match unsafe { handles::get(h) } {
        Some(Object::Texture(t)) => format!("{}x{}:f{}", t.width, t.height, t.dxgi_format),
        _ => "-".into(),
    };
    let mut s = String::from("[");
    for i in 0..c.count.min(8) as usize {
        if i > 0 {
            s.push(' ');
        }
        s.push_str(&d(c.rt[i].texture));
    }
    s.push(']');
    if c.has_depth & 1 != 0 {
        s.push_str(&format!(" depth {}", d(c.depth.texture)));
    }
    s
}

// ---- M4DX_STEREO_PASSES=N: the classification of frame N's passes, written to
// M4DX_STEREO_PASSES_PATH (default /tmp/m4dx-stereo-passes.txt) ------------------------------------------

static FRAME: AtomicU32 = AtomicU32::new(0);

fn passes_frame() -> Option<u32> {
    static F: OnceLock<Option<u32>> = OnceLock::new();
    *F.get_or_init(|| std::env::var("M4DX_STEREO_PASSES").ok().and_then(|v| v.parse().ok()))
}

fn passlog_on() -> bool {
    passes_frame().is_some_and(|f| FRAME.load(Ordering::Relaxed) == f)
}

static PASSLOG: Mutex<String> = Mutex::new(String::new());

fn passlog_push(s: &str) {
    PASSLOG.lock().unwrap().push_str(s);
}

/// Present (active()): counts frames for M4DX_STEREO_PASSES.
pub fn on_present() {
    state().lock().unwrap().frame_camera = false;
    let f = FRAME.fetch_add(1, Ordering::Relaxed) + 1;
    if passes_frame() == Some(f - 1) {
        let path = std::env::var("M4DX_STEREO_PASSES_PATH").unwrap_or_else(|_| "/tmp/m4dx-stereo-passes.txt".into());
        let s = std::mem::take(&mut *PASSLOG.lock().unwrap());
        match std::fs::write(&path, format!("m4dx stereo sbs passes, frame {}\n{s}", f - 1)) {
            Ok(()) => eprintln!("m4dx: stereo sbs: pass list written to {path}"),
            Err(e) => eprintln!("m4dx: stereo sbs: {path}: {e}"),
        }
    }
}

/// The lists of one ExecuteCommandLists with the right eye's appended.
pub struct Extended {
    pub lists: Vec<wire::m4dx_cmd_list>,
    _right: Vec<Vec<u8>>,
}

// ---- descriptor-heap remap (GPU) --------------------------------------------------------------------

const REMAP_SRC: &str = "#include <metal_stdlib>\nusing namespace metal;\n\
struct Ent { ulong va; ulong id; ulong meta; };\n\
struct RemapArgs { device const Ent *src; device Ent *dst; device const ulong2 *map; uint n; uint m; };\n\
kernel void stereo_remap(constant RemapArgs &a [[buffer(0)]], uint i [[thread_position_in_grid]]) {\n\
    if (i >= a.n) return;\n\
    Ent e = a.src[i];\n\
    if (e.id != 0 && a.m != 0) {\n\
        uint lo = 0, hi = a.m;\n\
        while (lo < hi) { uint mid = (lo + hi) >> 1; if (a.map[mid].x < e.id) lo = mid + 1; else hi = mid; }\n\
        if (lo < a.m && a.map[lo].x == e.id) e.id = a.map[lo].y;\n\
    }\n\
    a.dst[i] = e;\n\
}\n";

struct Remap {
    pipeline: Mtl<ProtocolObject<dyn MTLComputePipelineState>>,
    table: Mtl<ProtocolObject<dyn MTL4ArgumentTable>>,
    args: Arc<Buffer>,
    next: AtomicU32,
}

const ARG_SLOTS: u64 = 1024;
const ARG_SIZE: u64 = 64;

fn remap_kernel(device: &Arc<Device>) -> Option<&'static Remap> {
    static R: OnceLock<Option<Remap>> = OnceLock::new();
    R.get_or_init(|| {
        let lib = match device.mtl.newLibraryWithSource_options_error(&NSString::from_str(REMAP_SRC), None) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("m4dx: stereo sbs: remap kernel: {e:?}");
                return None;
            }
        };
        let f = lib.newFunctionWithName(&NSString::from_str("stereo_remap"))?;
        let pipeline = device.mtl.newComputePipelineStateWithFunction_error(&f).ok()?;
        let td = MTL4ArgumentTableDescriptor::new();
        td.setMaxBufferBindCount(1);
        let table = device.mtl.newArgumentTableWithDescriptor_error(&td).ok()?;
        let args = Arc::new(Buffer::create(device, ARG_SLOTS * ARG_SIZE, wire::M4DX_HEAP_UPLOAD)?);
        Some(Remap { pipeline: Mtl(pipeline), table: Mtl(table), args, next: AtomicU32::new(0) })
    })
    .as_ref()
}

impl State {
    /// A new camera size: textures already judged shared are judged again.
    fn add_aspect(&mut self, a: (u32, u32)) {
        if a.0 == 0 || a.1 == 0 || self.aspects.iter().any(|b| same_aspect(a.0, a.1, *b)) {
            return;
        }
        eprintln!("m4dx: stereo sbs: camera size {}x{}", a.0, a.1);
        self.aspects.push(a);
        self.twins.retain(|_, t| t.is_some());
    }
}

/// `M4DX_STEREO_CAMERA=WxH` adds a camera size by hand; otherwise the depth target of every render pass
/// with at least 64 draws that isn't square (shadow maps are) is one.
fn learn_aspects(st: &mut State, mut bytes: &[u8]) {
    static FIXED: OnceLock<Option<(u32, u32)>> = OnceLock::new();
    if let Some(a) = *FIXED.get_or_init(|| {
        std::env::var("M4DX_STEREO_CAMERA").ok().and_then(|v| v.split_once('x').and_then(|(a, b)| Some((a.trim().parse().ok()?, b.trim().parse().ok()?))))
    }) {
        st.add_aspect(a);
        return;
    }
    let mut depth = 0u64;
    let mut draws = 0u32;
    let mut colour = false;
    // A camera's render size is no larger than the eye (render scale <= 100 %) and its main passes write colour.
    // Shadow passes are depth-only, and atlases aren't always square (Satisfactory: 4096x2048, which was taken for a
    // camera: its shadow maps got twins and the right eye's shift).
    let (ew, eh) = (EYE_W.load(Ordering::Relaxed), EYE_H.load(Ordering::Relaxed));
    let done = |st: &mut State, depth: u64, draws: u32, colour: bool| {
        if depth != 0 && draws >= 64 && colour {
            if let Some(Object::Texture(t)) = unsafe { handles::get(depth) } {
                let fits = ew == 0 || (t.width <= ew + 1 && t.height <= eh + 1);
                if t.width != t.height && t.width >= 256 && t.height >= 256 && fits {
                    st.add_aspect((t.width, t.height));
                }
            }
        }
    };
    while let Some(h) = read::<wire::m4dx_cmd_header>(bytes) {
        let size = h.size as usize;
        if size < size_of::<wire::m4dx_cmd_header>() || size > bytes.len() {
            return;
        }
        let rec = &bytes[..size];
        bytes = &bytes[size..];
        match h.op as u32 {
            wire::M4DX_OP_SET_RENDER_TARGETS => {
                done(st, depth, draws, colour);
                let Some(c) = read::<wire::m4dx_cmd_set_render_targets>(rec) else { return };
                depth = if c.has_depth & 1 != 0 { c.depth.texture } else { 0 };
                colour = c.rt.iter().take(c.count.min(8) as usize).any(|v| v.texture != 0);
                draws = 0;
            }
            wire::M4DX_OP_DRAW | wire::M4DX_OP_DRAW_INDEXED | wire::M4DX_OP_EXECUTE_INDIRECT => draws += 1,
            _ => {}
        }
    }
    done(st, depth, draws, colour);
}

impl State {
    /// The (id, twin id) table, rebuilt when twins changed.
    fn map_table(&mut self, device: &Arc<Device>) -> Option<(u64, u32)> {
        if self.ids_dirty || self.map.is_none() {
            self.ids_dirty = false;
            let mut v: Vec<(u64, u64)> = self.ids.iter().map(|(a, b)| (*a, *b)).collect();
            v.sort_unstable();
            let b = Arc::new(Buffer::create(device, (v.len().max(1) * 16) as u64, wire::M4DX_HEAP_UPLOAD)?);
            unsafe { std::ptr::copy_nonoverlapping(v.as_ptr() as *const u8, b.cpu_ptr as *mut u8, v.len() * 16) };
            if let Some((old, _)) = self.map.take() {
                self.old_maps.push_back(old);
                // The GPU is at most a few frames behind; a table is only read by the remap of its call.
                while self.old_maps.len() > 64 {
                    self.old_maps.pop_front();
                }
            }
            self.map = Some((b, v.len() as u32));
        }
        self.map.as_ref().map(|(b, n)| (b.gpu_va, *n))
    }
}

/// `M4DX_STEREO=sbs`, called at the start of every ExecuteCommandLists while `active()`: appends the
/// right eye's lists, and before them (in GPU order) rewrites the twin of each descriptor heap they use.
pub fn extend(q: &crate::queue::Queue, lists: &[wire::m4dx_cmd_list]) -> Option<Extended> {
    let mut st = state().lock().unwrap();
    let eye = (EYE_W.load(Ordering::Relaxed), EYE_H.load(Ordering::Relaxed));
    if st.eye != eye {
        st.eye = eye;
        st.add_aspect(eye);
    }
    for l in lists.iter().filter(|l| l.data != 0 && l.size != 0) {
        learn_aspects(&mut st, unsafe { std::slice::from_raw_parts(l.data as *const u8, l.size as usize) });
    }
    let mut heaps = Vec::new();
    let mut right = Vec::new();
    // For M4DX_STEREO_INTERLEAVE: the index of the list each right stream belongs to.
    let mut after = Vec::new();
    let mut n = Counts::default();
    for (i, l) in lists.iter().enumerate().filter(|(_, l)| l.data != 0 && l.size != 0) {
        let bytes = unsafe { std::slice::from_raw_parts(l.data as *const u8, l.size as usize) };
        if let Some(r) = right_stream(&mut st, bytes, &mut heaps, &mut n) {
            right.push(r);
            after.push(i);
        }
    }
    note_counts(n, right.len());
    if right.is_empty() {
        return None;
    }
    let device = q.device.clone();
    let k = remap_kernel(&device)?;
    let (map_va, map_n) = st.map_table(&device)?;
    let jobs: Vec<(u64, u64, u64)> = heaps
        .iter()
        .filter_map(|va| st.heaps.iter().find(|h| h.start == *va).map(|h| (h.start, h.twin.gpu_va, (h.end - h.start) / 24)))
        .collect();
    let fresh = std::mem::take(&mut st.fresh);
    drop(st);
    if !fresh.is_empty() {
        let mut qs = q.lock_now();
        let cb = q.begin(&mut qs)?;
        let enc = cb.computeCommandEncoder()?;
        enc.barrierAfterQueueStages_beforeStages_visibilityOptions(MTLStages::All, MTLStages::Blit, MTL4VisibilityOptions::Device);
        for (src, dst) in &fresh {
            unsafe { enc.copyFromTexture_toTexture(&src.mtl, &dst.mtl) };
        }
        enc.barrierAfterStages_beforeQueueStages_visibilityOptions(MTLStages::Blit, MTLStages::All, MTL4VisibilityOptions::Device);
        enc.endEncoding();
        q.end_and_commit(&mut qs, &cb);
    }
    if !jobs.is_empty() {
        let mut qs = q.lock_now();
        let cb = q.begin(&mut qs)?;
        let enc = cb.computeCommandEncoder()?;
        // Everything before (earlier right-eye runs read the twin heap) has finished.
        enc.barrierAfterQueueStages_beforeStages_visibilityOptions(MTLStages::All, MTLStages::Dispatch, MTL4VisibilityOptions::Device);
        enc.setComputePipelineState(&k.pipeline);
        enc.setArgumentTable(Some(&k.table));
        for (src, dst, count) in jobs {
            let slot = (k.next.fetch_add(1, Ordering::Relaxed) as u64) % ARG_SLOTS;
            let off = slot * ARG_SIZE;
            let mut a = [0u8; 40];
            a[0..8].copy_from_slice(&src.to_le_bytes());
            a[8..16].copy_from_slice(&dst.to_le_bytes());
            a[16..24].copy_from_slice(&map_va.to_le_bytes());
            a[24..28].copy_from_slice(&(count as u32).to_le_bytes());
            a[28..32].copy_from_slice(&map_n.to_le_bytes());
            unsafe {
                std::ptr::copy_nonoverlapping(a.as_ptr(), (k.args.cpu_ptr + off) as *mut u8, a.len());
                k.table.setAddress_atIndex(k.args.gpu_va + off, 0);
            }
            enc.dispatchThreads_threadsPerThreadgroup(MTLSize { width: count as _, height: 1, depth: 1 }, MTLSize { width: 64, height: 1, depth: 1 });
        }
        // Everything after waits for the twin heaps.
        enc.barrierAfterStages_beforeQueueStages_visibilityOptions(MTLStages::Dispatch, MTLStages::All, MTL4VisibilityOptions::Device);
        enc.endEncoding();
        q.end_and_commit(&mut qs, &cb);
    }
    let rl = |r: &Vec<u8>| wire::m4dx_cmd_list { data: r.as_ptr() as u64, size: r.len() as u64, enc: 0 };
    let all: Vec<wire::m4dx_cmd_list> = if interleave() {
        // Each right stream right after its own list: shared buffers and textures the list reads (instance lists that
        // later culling rewrites, transient memory aliased later in the submission) are as the left eye saw them.
        let mut v = Vec::with_capacity(lists.len() + right.len());
        let mut k = 0;
        for (i, l) in lists.iter().enumerate() {
            v.push(*l);
            while k < right.len() && after[k] == i {
                v.push(rl(&right[k]));
                k += 1;
            }
        }
        v
    } else {
        let mut v = lists.to_vec();
        v.extend(right.iter().map(rl));
        v
    };
    Some(Extended { lists: all, _right: right })
}

/// M4DX_STEREO_LOG=1: every 600 calls, what the right eye ran (render passes twice / once, draws with
/// the shifted variant / without one yet, dispatches).
fn note_counts(n: Counts, lists: usize) {
    if std::env::var_os("M4DX_STEREO_LOG").is_none() {
        return;
    }
    static ACC: Mutex<(u64, Counts, u64)> = Mutex::new((0, Counts { passes_twice: 0, passes_once: 0, draws_shifted: 0, draws_unshifted: 0, draws_failed: 0, dispatches: 0 }, 0));
    let mut a = ACC.lock().unwrap();
    a.0 += 1;
    a.1.passes_twice += n.passes_twice;
    a.1.passes_once += n.passes_once;
    a.1.draws_shifted += n.draws_shifted;
    a.1.draws_unshifted += n.draws_unshifted;
    a.1.draws_failed += n.draws_failed;
    a.1.dispatches += n.dispatches;
    a.2 += lists as u64;
    if a.0 % 600 == 0 {
        let c = a.1;
        eprintln!(
            "m4dx: stereo sbs: last 600 calls: render passes twice {} once {}, right-eye draws shifted {} not yet {} (failed {}, {} pipelines), dispatches again {}, right-eye lists {}, twins {} MB",
            c.passes_twice,
            c.passes_once,
            c.draws_shifted,
            c.draws_unshifted,
            c.draws_failed,
            VARIANTS_FAILED.load(Ordering::Relaxed),
            c.dispatches,
            a.2,
            TWIN_BYTES.load(Ordering::Relaxed) >> 20
        );
        a.1 = Counts::default();
        a.2 = 0;
    }
}

// ---- cursor in both eyes ----------------------------------------------------------------------------
// macOS draws the system cursor once, over the eye it is in; the same arrow is drawn into the other eye at
// the same eye position (stereo_reproject::cursor, the arrow of the reproject compose). `M4DX_STEREO_CURSOR=0`: no copy.

const CURSOR_MSL: &str = "#include <metal_stdlib>\nusing namespace metal;\nARROW\n\
struct CP { float2 cursor; float scale; float eye_x; };\n\
struct VO { float4 pos [[position]]; };\n\
vertex VO sbs_cursor_vs(uint vid [[vertex_id]]) {\n\
    float2 uv = float2((vid << 1) & 2, vid & 2); VO o; o.pos = float4(uv * float2(2, -2) + float2(-1, 1), 0, 1); return o;\n\
}\n\
fragment float4 sbs_cursor_fs(VO in [[stage_in]], constant CP &p [[buffer(0)]]) {\n\
    int2 q = int2(floor((in.pos.xy - float2(p.eye_x, 0) - p.cursor) / p.scale));\n\
    if (q.x < 0 || q.y < 0 || q.x >= 12 || q.y >= 19) discard_fragment();\n\
    uint code = (kArrow[q.y] >> (2 * q.x)) & 3u;\n\
    if (code == 0) discard_fragment();\n\
    return code == 1 ? float4(0, 0, 0, 1) : float4(1, 1, 1, 1);\n\
}\n";

struct CursorPipe {
    format: MTLPixelFormat,
    pipeline: Mtl<ProtocolObject<dyn MTLRenderPipelineState>>,
    table: Mtl<ProtocolObject<dyn MTL4ArgumentTable>>,
    args: Arc<Buffer>,
    next: AtomicU32,
}

fn cursor_pipe(device: &Arc<Device>, format: MTLPixelFormat) -> Option<Arc<CursorPipe>> {
    static P: Mutex<Option<Arc<CursorPipe>>> = Mutex::new(None);
    let mut g = P.lock().unwrap();
    if let Some(p) = g.as_ref().filter(|p| p.format == format) {
        return Some(p.clone());
    }
    let src = CURSOR_MSL.replace("ARROW", &crate::stereo_reproject::arrow_msl());
    let lib = device.mtl.newLibraryWithSource_options_error(&NSString::from_str(&src), None).ok()?;
    let pd = MTLRenderPipelineDescriptor::new();
    pd.setVertexFunction(lib.newFunctionWithName(&NSString::from_str("sbs_cursor_vs")).as_deref());
    pd.setFragmentFunction(lib.newFunctionWithName(&NSString::from_str("sbs_cursor_fs")).as_deref());
    unsafe { pd.colorAttachments().objectAtIndexedSubscript(0) }.setPixelFormat(format);
    let pipeline = device.mtl.newRenderPipelineStateWithDescriptor_error(&pd).ok()?;
    let td = MTL4ArgumentTableDescriptor::new();
    td.setMaxBufferBindCount(1);
    let table = device.mtl.newArgumentTableWithDescriptor_error(&td).ok()?;
    let args = Arc::new(Buffer::create(device, 64 * 16, wire::M4DX_HEAP_UPLOAD)?);
    let p = Arc::new(CursorPipe { format, pipeline: Mtl(pipeline), table: Mtl(table), args, next: AtomicU32::new(0) });
    *g = Some(p.clone());
    Some(p)
}

fn cursor_on() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_STEREO_CURSOR").map_or(true, |v| v.trim() != "0"))
}

/// Present (active()), after both eyes are drawn into `target` (`eye_w` pixels each) in `enc`: the cursor
/// copy in the eye macOS doesn't draw it in.
pub fn draw_cursor(device: &Arc<Device>, enc: &ProtocolObject<dyn MTL4RenderCommandEncoder>, format: MTLPixelFormat, target_w: u32, target_h: u32, eye_w: u32) {
    if !cursor_on() {
        return;
    }
    let Some(c) = crate::stereo_reproject::cursor(crate::macview::screen_rect(), target_w, target_h, eye_w) else { return };
    let Some(p) = cursor_pipe(device, format) else { return };
    let eyes: &[f32] = if c.eye > 1.5 { &[0.0, 1.0] } else { std::slice::from_ref(&c.eye) };
    enc.setRenderPipelineState(&p.pipeline);
    enc.setViewport(MTLViewport { originX: 0.0, originY: 0.0, width: target_w as f64, height: target_h as f64, znear: 0.0, zfar: 1.0 });
    for &e in eyes {
        let x0 = e * eye_w as f32 + c.x;
        let (sx, sy) = (x0.max(0.0) as u32, c.y.max(0.0) as u32);
        if sx >= target_w || sy >= target_h {
            continue;
        }
        let (w, h) = (((12.0 * c.scale).ceil() as u32 + 1).min(target_w - sx), ((19.0 * c.scale).ceil() as u32 + 1).min(target_h - sy));
        let off = (p.next.fetch_add(1, Ordering::Relaxed) as u64 % 64) * 16;
        let v: [f32; 4] = [c.x, c.y, c.scale, e * eye_w as f32];
        unsafe {
            std::ptr::copy_nonoverlapping(v.as_ptr() as *const u8, (p.args.cpu_ptr + off) as *mut u8, 16);
            p.table.setAddress_atIndex(p.args.gpu_va + off, 0);
        }
        enc.setArgumentTable_atStages(&p.table, MTLRenderStages::Fragment);
        enc.setScissorRect(MTLScissorRect { x: sx as _, y: sy as _, width: w as _, height: h as _ });
        unsafe { enc.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3) };
    }
}
