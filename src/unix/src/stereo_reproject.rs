// SPDX-License-Identifier: LGPL-3.0-or-later
//! `M4DX_STEREO=reproject` ("simulated 3D", research/stereo.md §3): both eyes made at present from the game's
//! one image, the scene depth and the UI layer that `stereo_cut` finds. Native Metal in the present command
//! buffer: two compute kernels (temporal disparity at eye size, per-eye envelope) and one full-screen draw over
//! the two-eye drawable (per-eye march, hole fill, UI flat, cursor). Shader: stereo_reproject.metal, a port of
//! sfstereo's compose (Gioele's code, adapted with his permission; credits in the shader's header).
//!
//! Settings (environment, read once; the defaults are sfstereo's tuned values):
//! - The disparity model (max disparity, zero-parallax distance, pop-out, knee, IPD / screen / depth strength) is
//!   shared with sbs: see `stereo::model`. `M4DX_STEREO_LEFT_SHARE=<0..1>` the left eye's share of the disparity
//!   (default 0: the left eye is the game's image and the right eye carries the whole disparity, as in sbs; 0.5 is
//!   sfstereo's symmetric split). `M4DX_STEREO_NEAR_CM` the near plane used to linearise the scene depth (10);
//!   `M4DX_STEREO_NEAR_AUTO=1` replaces it with the one read from the game's projection (stereo_near.rs).
//! - `M4DX_STEREO_EDGE=black`: the band past the image edge is black (default: the edge texel, clamped).
//!   `M4DX_STEREO_EDGE=window`: a floating stereo window instead, a straight black band as wide as this frame's widest
//!   missing strip at the right eye's left edge (grows at once, shrinks by `M4DX_STEREO_EDGE_SHRINK` px per frame,
//!   default 0.25), with a `M4DX_STEREO_EDGE_RAMP` px soft edge (default 3).
//! - `M4DX_STEREO_RESAMPLE=linear`: bilinear fetch for the warped eye (default: Catmull-Rom along x; bilinear softens
//!   it by an amount that depends on the disparity's fractional part, so detail pulses in motion).
//! - `M4DX_STEREO_BISECT` refine iterations after the march hit (3; was 6: same image to within 1/255 on 99.9 % of
//!   the pixels of an HZD capture, -0.07 ms per compose on the M2 Pro).
//! - `M4DX_STEREO_DEPTH_REVERSED=0|1`: default auto, from the depth's clear value (HZD: 1.0, not reversed).
//! - `M4DX_STEREO_FILL=0|2|3` hole fill (3: clone the background next to the edge), `M4DX_STEREO_ENVG` envelope
//!   slope (16), `M4DX_STEREO_EMA` weight of the current frame in the temporal disparity (1: none; was 0.15, which kept thin moving
//!   objects at the background's disparity for several frames: Satisfactory walk error vs the real eye -8..-12 %, edges -13 %,
//!   no more flicker on a still camera), `M4DX_STEREO_STEPS` march steps for the full shift (12; was 16; an eye with half the shift takes half),
//!   `M4DX_STEREO_UI_THRESH` UI alpha threshold (2/255), `M4DX_STEREO_SWAP=1` swaps the eyes,
//!   `M4DX_STEREO_CURSOR=0` no cursor copy, `M4DX_STEREO_DEBUG=1|5|8` (disparity, UI alpha, scene/UI snapshots).
use std::sync::Arc;

use objc2::runtime::{AnyClass, ProtocolObject};
use objc2::msg_send;
use objc2_foundation::NSString;
use objc2_metal::*;

use crate::device::{Device, Mtl, Texture};
use crate::stereo_cut::FrameCut;

const MSL: &str = include_str!("stereo_reproject.metal");

/// The cursor arrow (12x19): B black, W white.
const ARROW: [&str; 19] = [
    "B...........", "BB..........", "BWB.........", "BWWB........", "BWWWB.......", "BWWWWB......", "BWWWWWB.....",
    "BWWWWWWB....", "BWWWWWWWB...", "BWWWWWWWWB..", "BWWWWWWWWWB.", "BWWWWWWBBBBB", "BWWWBWWB....", "BWWBBWWB....",
    "BWB..BWWB...", "BB...BWWB...", "B.....BWWB..", "......BWWB..", ".......BB...",
];

/// `constant uint kArrow[19]`: the arrow as 2-bit codes per pixel (shared with stereo_sbs.rs's cursor).
pub(crate) fn arrow_msl() -> String {
    let rows: Vec<String> = ARROW
        .iter()
        .map(|r| {
            let v = r.chars().enumerate().fold(0u32, |a, (i, ch)| a | (match ch { 'B' => 1, 'W' => 2, _ => 0 } << (2 * i)));
            format!("{v:#x}u")
        })
        .collect();
    format!("constant uint kArrow[19] = {{ {} }};", rows.join(", "))
}

fn source() -> String {
    MSL.replace("CURSOR_BITMAP", &arrow_msl())
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Params {
    out_size: [f32; 2],
    src_size: [f32; 2],
    max_disp: f32,
    zpd: f32,
    near_cm: f32,
    pop_out: f32,
    has_depth: f32,
    has_scene: f32,
    steps: f32,
    ui_thresh: f32,
    swap_eyes: f32,
    debug: f32,
    depth_rev: f32,
    env_g: f32,
    t_alpha: f32,
    pop_knee: f32,
    cur_med: f32,
    tex_fill: f32,
    cursor: [f32; 2],
    cursor_eye: f32,
    cursor_scale: f32,
    has_snap: f32,
    reset: f32,
    eye_k: [f32; 2],
    edge_clamp: f32,
    cubic: f32,
    bisect: f32,
    aa: f32,
    edge_window: f32,
    edge_ramp: f32,
    edge_shrink: f32,
    pad3: f32,
}

struct Cfg {
    max_disp: f32,
    zpd: f32,
    near_cm: f32,
    pop_out: f32,
    knee: f32,
    eye_k: [f32; 2],
    steps: f32,
    env_g: f32,
    ema: f32,
    fill: f32,
    cur_med: f32,
    ui_thresh: f32,
    swap: f32,
    debug: f32,
    depth_rev: Option<bool>,
    cursor: bool,
    edge_clamp: f32,
    cubic: f32,
    bisect: f32,
    aa: f32,
    edge_window: f32,
    edge_ramp: f32,
    edge_shrink: f32,
}

fn envf(k: &str, d: f32) -> f32 {
    std::env::var(k).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(d)
}

fn cfg() -> &'static Cfg {
    static C: std::sync::OnceLock<Cfg> = std::sync::OnceLock::new();
    C.get_or_init(|| {
        let m = crate::stereo::model();
        let c = Cfg {
            max_disp: m.max_disp,
            // the shader linearises the scene depth to centimetres with near_cm (reversed-Z, near plane near_cm)
            zpd: m.zpd * 100.0,
            near_cm: envf("M4DX_STEREO_NEAR_CM", 10.0),
            pop_out: m.pop,
            knee: m.knee,
            eye_k: [m.left_share, 1.0 - m.left_share],
            steps: envf("M4DX_STEREO_STEPS", 12.0).clamp(1.0, 64.0),
            env_g: envf("M4DX_STEREO_ENVG", 16.0).max(0.0),
            ema: envf("M4DX_STEREO_EMA", 1.0),
            fill: envf("M4DX_STEREO_FILL", 3.0),
            cur_med: envf("M4DX_STEREO_CURMED", 0.0),
            ui_thresh: envf("M4DX_STEREO_UI_THRESH", 2.0 / 255.0),
            swap: envf("M4DX_STEREO_SWAP", 0.0),
            debug: envf("M4DX_STEREO_DEBUG", 0.0),
            depth_rev: std::env::var("M4DX_STEREO_DEPTH_REVERSED").ok().map(|v| v.trim() == "1"),
            cursor: std::env::var("M4DX_STEREO_CURSOR").map_or(true, |v| v.trim() != "0"),
            edge_clamp: if std::env::var("M4DX_STEREO_EDGE").is_ok_and(|v| v.trim() == "black") { 0.0 } else { 1.0 },
            cubic: if std::env::var("M4DX_STEREO_RESAMPLE").is_ok_and(|v| v.trim() == "linear") { 0.0 } else { 1.0 },
            bisect: envf("M4DX_STEREO_BISECT", 3.0).clamp(0.0, 12.0).round(),
            // silhouette supersampling radius in px (2x2 sub-pixel marches where the disparity map jumps); 0 = off
            aa: envf("M4DX_STEREO_AA", 0.0).clamp(0.0, 8.0),
            // M4DX_STEREO_EDGE=window: floating stereo window (straight black band over the right eye's missing strip)
            edge_window: if std::env::var("M4DX_STEREO_EDGE").is_ok_and(|v| v.trim() == "window") { 1.0 } else { 0.0 },
            edge_ramp: envf("M4DX_STEREO_EDGE_RAMP", 3.0).clamp(0.0, 32.0),
            edge_shrink: envf("M4DX_STEREO_EDGE_SHRINK", 0.25).clamp(0.0, 64.0),
        };
        eprintln!(
            "m4dx: stereo reproject: near {} cm, eye shares {:?}, fill {}, env_g {}, ema {}, steps {}, depth reversed {:?}, cubic {}",
            c.near_cm, c.eye_k, c.fill, c.env_g, c.ema, c.steps, c.depth_rev, c.cubic
        );
        c
    })
}

type Tex = Mtl<ProtocolObject<dyn MTLTexture>>;

fn cl(t: &Tex) -> Tex {
    Mtl(t.0.clone())
}

pub struct Reproject {
    device: Arc<Device>,
    pst: Mtl<ProtocolObject<dyn MTLComputePipelineState>>,
    pse: Mtl<ProtocolObject<dyn MTLComputePipelineState>>,
    band_k: Mtl<ProtocolObject<dyn MTLComputePipelineState>>,
    band_step: Mtl<ProtocolObject<dyn MTLComputePipelineState>>,
    /// Floating stereo window state (sfs_band): this frame's missing strip (atomic) and the smoothed band, px.
    band: crate::device::Buffer,
    compose: Mtl<ProtocolObject<dyn MTLRenderPipelineState>>,
    fmt: MTLPixelFormat,
    ctable: Mtl<ProtocolObject<dyn MTL4ArgumentTable>>,
    rtable: Mtl<ProtocolObject<dyn MTL4ArgumentTable>>,
    consts: crate::device::Buffer,
    slot: usize,
    /// Temporal disparity (ping-pong) and the per-eye envelope, at eye size.
    h: [Option<Tex>; 2],
    env: Option<Tex>,
    size: (u32, u32),
    frame: u64,
    /// Textures the last presents' command buffers use (MTL4 command buffers don't retain them).
    keep: std::collections::VecDeque<(Vec<Arc<Texture>>, Vec<Tex>)>,
    resets: u64,
}
unsafe impl Send for Reproject {}

const SLOTS: usize = 16;
const SLOT_BYTES: usize = 256;

impl Reproject {
    pub fn new(device: &Arc<Device>, fmt: MTLPixelFormat) -> Result<Reproject, String> {
        let _ = cfg();
        let lib = device.mtl.newLibraryWithSource_options_error(&NSString::from_str(&source()), None).map_err(|e| format!("stereo shader: {e:?}"))?;
        let f = |n: &str| lib.newFunctionWithName(&NSString::from_str(n)).ok_or(format!("stereo shader: no {n}"));
        let (fpst, fpse, fvs, ffs) = (f("sfs_pst")?, f("sfs_pse")?, f("sfs_vs")?, f("sfs_compose")?);
        let pst = device.mtl.newComputePipelineStateWithFunction_error(&fpst).map_err(|e| format!("{e:?}"))?;
        let pse = device.mtl.newComputePipelineStateWithFunction_error(&fpse).map_err(|e| format!("{e:?}"))?;
        let (fband, fstep) = (f("sfs_band")?, f("sfs_band_step")?);
        let band_k = device.mtl.newComputePipelineStateWithFunction_error(&fband).map_err(|e| format!("{e:?}"))?;
        let band_step = device.mtl.newComputePipelineStateWithFunction_error(&fstep).map_err(|e| format!("{e:?}"))?;
        let band = crate::device::Buffer::create(device, 16, crate::wire::M4DX_HEAP_UPLOAD).ok_or("stereo band")?;
        unsafe { std::ptr::write_bytes(band.cpu_ptr as *mut u8, 0, 16) };
        let pd = MTLRenderPipelineDescriptor::new();
        pd.setVertexFunction(Some(&fvs));
        pd.setFragmentFunction(Some(&ffs));
        unsafe { pd.colorAttachments().objectAtIndexedSubscript(0) }.setPixelFormat(fmt);
        let compose = device.mtl.newRenderPipelineStateWithDescriptor_error(&pd).map_err(|e| format!("{e:?}"))?;
        let table = || {
            let td = MTL4ArgumentTableDescriptor::new();
            td.setMaxTextureBindCount(4);
            td.setMaxBufferBindCount(2);
            device.mtl.newArgumentTableWithDescriptor_error(&td).map_err(|e| format!("{e:?}"))
        };
        let consts = crate::device::Buffer::create(device, (SLOTS * SLOT_BYTES) as u64, crate::wire::M4DX_HEAP_UPLOAD).ok_or("stereo constants")?;
        Ok(Reproject {
            device: device.clone(),
            pst: Mtl(pst),
            pse: Mtl(pse),
            band_k: Mtl(band_k),
            band_step: Mtl(band_step),
            band,
            compose: Mtl(compose),
            fmt,
            ctable: Mtl(table()?),
            rtable: Mtl(table()?),
            consts,
            slot: 0,
            h: [None, None],
            env: None,
            size: (0, 0),
            frame: 0,
            keep: Default::default(),
            resets: 0,
        })
    }

    /// The per-eye envelope map of the last compose (RG16Float, eye size), for M4DX_STEREO_COMPARE dumps.
    pub fn env_map(&self) -> Option<Tex> {
        self.env.as_ref().map(cl)
    }

    pub fn format(&self) -> MTLPixelFormat {
        self.fmt
    }

    fn map(&self, w: u32, h: u32) -> Option<Tex> {
        let d = MTLTextureDescriptor::new();
        d.setTextureType(MTLTextureType::Type2D);
        d.setPixelFormat(MTLPixelFormat::RG16Float);
        unsafe {
            d.setWidth(w as usize);
            d.setHeight(h as usize);
        }
        d.setStorageMode(MTLStorageMode::Private);
        d.setUsage(MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite);
        let t = self.device.mtl.newTextureWithDescriptor(&d)?;
        self.device.add_resident(ProtocolObject::from_ref(&*t));
        Some(Mtl(t))
    }

    /// Encodes the two eyes of `back` into `drawable` (two eyes wide) in `cb`, after everything before it on the queue.
    pub fn encode(&mut self, cb: &ProtocolObject<dyn MTL4CommandBuffer>, drawable: &ProtocolObject<dyn MTLTexture>, back: &Texture, cut: Option<FrameCut>, cursor: Option<Cursor>) -> Result<(), &'static str> {
        let c = cfg();
        let (w, h) = (back.width, back.height);
        let mut kept: Vec<Tex> = Vec::new();
        if self.size != (w, h) || self.env.is_none() {
            for t in self.h.iter_mut().chain(std::iter::once(&mut self.env)).filter_map(Option::take) {
                kept.push(t);
            }
            self.h = [self.map(w, h), self.map(w, h)];
            self.env = self.map(w, h);
            self.size = (w, h);
            self.resets = 0;
        }
        let (Some(h0), Some(h1), Some(env)) = (self.h[0].as_ref().map(cl), self.h[1].as_ref().map(cl), self.env.as_ref().map(cl)) else { return Err("stereo maps") };
        let cur = (self.frame & 1) as usize;
        let (hc, hp) = if cur == 0 { (h0, h1) } else { (h1, h0) };
        self.frame += 1;

        let roles = cut.as_ref().map(|c| &c.roles);
        let depth = cut.as_ref().and_then(|c| c.depth_snap.as_ref().map(cl)).filter(|d| {
            matches!(d.pixelFormat(), MTLPixelFormat::Depth32Float | MTLPixelFormat::Depth32Float_Stencil8 | MTLPixelFormat::Depth16Unorm | MTLPixelFormat::Depth24Unorm_Stencil8)
        });
        let scene = cut.as_ref().and_then(|c| c.scene_snap.as_ref().map(cl));
        let ui = roles.and_then(|r| r.ui.clone());
        let has_scene = if ui.is_some() {
            2.0
        } else if roles.is_some_and(|r| r.scene_bb) && scene.is_some() {
            1.0
        } else {
            0.0
        };
        let depth_rev = c.depth_rev.or(roles.and_then(|r| r.depth_reversed)).unwrap_or(false);
        if depth.is_none() {
            self.resets = 0;
        }
        let mut p = Params {
            out_size: [drawable.width() as f32, drawable.height() as f32],
            src_size: [w as f32, h as f32],
            max_disp: c.max_disp,
            // Depth-relative model: only zpd / near matters to the linearisation (lin = near / z), so zpd follows the near.
            zpd: crate::stereo::model().zpd_near.map_or(c.zpd, |z| z * crate::stereo_near::near_cm().unwrap_or(c.near_cm)),
            near_cm: crate::stereo_near::near_cm().unwrap_or(c.near_cm),
            pop_out: c.pop_out,
            has_depth: if depth.is_some() { 1.0 } else { 0.0 },
            has_scene,
            steps: c.steps,
            ui_thresh: c.ui_thresh,
            swap_eyes: c.swap,
            debug: c.debug,
            depth_rev: if depth_rev { 1.0 } else { 0.0 },
            env_g: c.env_g,
            t_alpha: c.ema,
            pop_knee: c.knee,
            cur_med: c.cur_med,
            tex_fill: c.fill,
            cursor: [0.0; 2],
            cursor_eye: -1.0,
            cursor_scale: 1.0,
            has_snap: if scene.is_some() { 1.0 } else { 0.0 },
            reset: if self.resets == 0 { 1.0 } else { 0.0 },
            eye_k: c.eye_k,
            edge_clamp: c.edge_clamp,
            cubic: c.cubic,
            bisect: c.bisect,
            aa: c.aa,
            edge_window: c.edge_window,
            edge_ramp: c.edge_ramp,
            edge_shrink: c.edge_shrink,
            pad3: 0.0,
        };
        if let (Some(k), true) = (cursor, c.cursor) {
            p.cursor = [k.x, k.y];
            p.cursor_eye = k.eye;
            p.cursor_scale = k.scale;
        }
        let slot = self.slot;
        self.slot = (self.slot + 1) % SLOTS;
        let off = slot * SLOT_BYTES;
        unsafe { std::ptr::write_unaligned((self.consts.cpu_ptr as usize + off) as *mut Params, p) };
        let addr = self.consts.gpu_va + off as u64;

        let rid = |t: &ProtocolObject<dyn MTLTexture>| t.gpuResourceID();
        if let Some(d) = depth.as_ref() {
            let enc = cb.computeCommandEncoder().ok_or("no stereo compute encoder")?;
            crate::queue::full_barrier(ProtocolObject::from_ref(&*enc));
            let grid = MTLSize { width: w as usize, height: h as usize, depth: 1 };
            let tg = MTLSize { width: 16, height: 16, depth: 1 };
            unsafe {
                self.ctable.setAddress_atIndex(addr, 0);
                self.ctable.setTexture_atIndex(rid(d), 0);
                self.ctable.setTexture_atIndex(rid(&hp), 1);
                self.ctable.setTexture_atIndex(rid(&hc), 2);
            }
            enc.setComputePipelineState(&self.pst);
            enc.setArgumentTable(Some(&self.ctable));
            enc.dispatchThreads_threadsPerThreadgroup(grid, tg);
            if c.env_g > 0.0 {
                enc.barrierAfterEncoderStages_beforeEncoderStages_visibilityOptions(MTLStages::Dispatch, MTLStages::Dispatch, MTL4VisibilityOptions::Device);
                unsafe {
                    self.ctable.setTexture_atIndex(rid(&hc), 0);
                    self.ctable.setTexture_atIndex(rid(&env), 1);
                }
                enc.setComputePipelineState(&self.pse);
                enc.setArgumentTable(Some(&self.ctable));
                enc.dispatchThreads_threadsPerThreadgroup(grid, tg);
            }
            if c.edge_window > 0.0 {
                // The strip only spans the leftmost columns the largest disparity can reach.
                let cols = ((c.max_disp * c.eye_k[1] * w as f32).ceil() as usize + 2).min(w as usize);
                enc.barrierAfterEncoderStages_beforeEncoderStages_visibilityOptions(MTLStages::Dispatch, MTLStages::Dispatch, MTL4VisibilityOptions::Device);
                unsafe {
                    self.ctable.setTexture_atIndex(rid(&hc), 0);
                    self.ctable.setAddress_atIndex(self.band.gpu_va, 1);
                }
                enc.setComputePipelineState(&self.band_k);
                enc.setArgumentTable(Some(&self.ctable));
                enc.dispatchThreads_threadsPerThreadgroup(MTLSize { width: cols, height: h as usize, depth: 1 }, MTLSize { width: 16, height: 16, depth: 1 });
                enc.barrierAfterEncoderStages_beforeEncoderStages_visibilityOptions(MTLStages::Dispatch, MTLStages::Dispatch, MTL4VisibilityOptions::Device);
                enc.setComputePipelineState(&self.band_step);
                enc.setArgumentTable(Some(&self.ctable));
                enc.dispatchThreads_threadsPerThreadgroup(MTLSize { width: 1, height: 1, depth: 1 }, MTLSize { width: 1, height: 1, depth: 1 });
            }
            enc.endEncoding();
            self.resets += 1;
        }

        let rp = MTL4RenderPassDescriptor::new();
        let att = unsafe { rp.colorAttachments().objectAtIndexedSubscript(0) };
        att.setTexture(Some(drawable));
        att.setLoadAction(MTLLoadAction::DontCare);
        att.setStoreAction(MTLStoreAction::Store);
        let enc = cb.renderCommandEncoderWithDescriptor(&rp).ok_or("no present encoder")?;
        crate::queue::full_barrier(ProtocolObject::from_ref(&*enc));
        enc.setRenderPipelineState(&self.compose);
        let fin = &*back.mtl;
        let disp = if c.env_g > 0.0 { &env } else { &hc };
        unsafe {
            self.rtable.setAddress_atIndex(addr, 0);
            self.rtable.setTexture_atIndex(rid(fin), 0);
            self.rtable.setTexture_atIndex(rid(ui.as_ref().map_or(fin, |u| &*u.mtl)), 1);
            self.rtable.setTexture_atIndex(rid(scene.as_deref().unwrap_or(fin)), 2);
            self.rtable.setTexture_atIndex(rid(disp), 3);
            self.rtable.setAddress_atIndex(self.band.gpu_va, 1);
        }
        enc.setArgumentTable_atStages(&self.rtable, MTLRenderStages::Fragment);
        unsafe { enc.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3) };
        enc.endEncoding();

        // Keep what this present reads alive until a few presents later (the game may release its textures).
        let mut games: Vec<Arc<Texture>> = Vec::new();
        if let Some(r) = roles {
            games.extend(r.ui.iter().cloned());
            games.extend(r.scene.iter().cloned());
            games.extend(r.depth.iter().cloned());
        }
        kept.extend(depth);
        kept.extend(scene);
        self.keep.push_back((games, kept));
        while self.keep.len() > 6 {
            self.keep.pop_front();
        }
        Ok(())
    }
}

/// The cursor copy for the compose: hot spot in eye pixels, which eye gets it (0/1, 2 both) and its scale.
#[derive(Clone, Copy)]
pub struct Cursor {
    pub x: f32,
    pub y: f32,
    pub eye: f32,
    pub scale: f32,
}

/// Where the macOS cursor is over the view, in drawable pixels: the copy goes to the other eye at the same
/// eye position. None when it is hidden or outside the view. `rect`: the view's frame on screen (points,
/// bottom-left origin), from `macview`.
pub fn cursor(rect: Option<[f64; 4]>, drawable_w: u32, drawable_h: u32, eye_w: u32) -> Option<Cursor> {
    let [rx, ry, rw, rh] = rect?;
    if rw <= 0.0 || rh <= 0.0 || !cursor_visible() {
        return None;
    }
    let cls = AnyClass::get(c"NSEvent")?;
    let m: objc2_core_foundation::CGPoint = unsafe { msg_send![cls, mouseLocation] };
    let (fx, fy) = ((m.x - rx) / rw, 1.0 - (m.y - ry) / rh);
    if !(0.0..1.0).contains(&fx) || !(0.0..1.0).contains(&fy) {
        return None;
    }
    let (px, py) = (fx * drawable_w as f64, fy * drawable_h as f64);
    let eye = (px / eye_w as f64).floor().clamp(0.0, 1.0);
    Some(Cursor { x: (px - eye * eye_w as f64) as f32, y: py as f32, eye: (1.0 - eye) as f32, scale: ((drawable_w as f64 / rw).max(1.0)) as f32 })
}

/// CGCursorIsVisible (CoreGraphics; deprecated but present): the game hides the cursor in gameplay.
fn cursor_visible() -> bool {
    type F = unsafe extern "C" fn() -> i32;
    static P: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let p = *P.get_or_init(|| unsafe { crate::macview::dlsym_default(c"CGCursorIsVisible") } as usize);
    if p == 0 {
        return true;
    }
    let f: F = unsafe { std::mem::transmute(p) };
    unsafe { f() != 0 }
}
