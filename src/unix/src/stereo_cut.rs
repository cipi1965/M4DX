// SPDX-License-Identifier: LGPL-3.0-or-later
//! Stereo UI cut (research/stereo.md §2), shared by `M4DX_STEREO=reproject` and `sbs`.
//!
//! Both stereo modes need to know, per frame, where the 3D scene ends and the UI starts. This module reads it
//! from the bindings of the queue that presents, in GPU submission order (the same command streams as the
//! `M4DX_STEREO_TRACE` trace), and finds by role, not by texture id:
//! - **depth** (`D`): the depth attachment of the last depth-tested pass before the UI (aspect within 2 % of the
//!   back buffer's and at least half its width: the render size, which need not be the window size);
//! - **UI layer** (`U`): a colour target with alpha that is cleared after a depth-tested pass and then drawn into
//!   (2+ draws, no render-size depth attached) before the first back-buffer pass; of several, the one drawn last;
//! - **scene** (`S`): the image the UI is composited over: of the textures made shader-readable for the pass that
//!   consumes `U`, the largest colour target written between the depth pass and that consumer (fallback:
//!   the last such target written before the UI);
//! - fallback without a UI layer (UI drawn straight into the back buffer in a later list): the back buffer after
//!   the first list that writes it, as sfstereo's `ui_snap_bind` snapshot (the compose then finds the UI by the
//!   difference between that snapshot and the final image).
//!
//! The roles of frame N become the plan of frame N+1: the scene is snapshotted after the list that writes it for
//! the k-th time this frame (k from frame N), the depth either at the same point or after the list holding the
//! m-th pass on it, whichever frame N showed to be before any reuse. A snapshot is a copy in a command buffer of
//! its own between two parts of the ExecuteCommandLists call (the call is split at that list boundary, so the
//! copy sees exactly what the earlier lists wrote and later lists can't overwrite it first). At present the same
//! frame is analysed again: a snapshot counts only if frame N+1's roles say it was taken at the right place.
//!
//! The UI layer itself is not copied: the compose samples it at present, when the analysis shows nothing wrote
//! it after its last UI draw. Everything here runs only with `M4DX_STEREO=reproject|sbs` and the SBS output on
//! (`set_queue`); otherwise `queue.rs` doesn't call in (one relaxed load per submit, `stereo::hooked`).
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use objc2::runtime::ProtocolObject;
use objc2_metal::*;

use crate::device::{Mtl, Texture};
use crate::wire;

type Tex = Arc<Texture>;

fn id(t: &Tex) -> usize {
    Arc::as_ptr(t) as usize
}

/// One render pass, as bound by OMSetRenderTargets (draws counted until the next binding change).
#[derive(Clone)]
pub struct Pass {
    pub rts: Vec<Tex>,
    pub depth: Option<Tex>,
    pub depth_ro: bool,
    pub draws: u32,
    /// The render targets' handles (as bound), for a snapshot copy recorded into the list.
    pub rt_h: Vec<u64>,
    /// Byte offset in its list where the pass ends (the record that ended it, or the list's end).
    pub end: u32,
}

#[derive(Clone)]
pub enum Kind {
    Pass(Pass),
    ClearRtv(Tex),
    /// texture, clear depth value (D3D12_CLEAR_FLAG_DEPTH set)
    ClearDsv(Tex, Option<f32>),
    /// Copy or resolve destination.
    Written(Tex),
    /// Output of a DLSS upscale (M4DX's nvngx, M4DX_OP_UPSCALE): written like a copy.
    Upscaled(Tex),
    /// Transitioned into a shader-readable state.
    Srv(Tex),
}

#[derive(Clone)]
pub struct Ev {
    /// List number within the frame (0-based, submission order on the presenting queue).
    pub list: u32,
    pub kind: Kind,
}

impl Ev {
    fn writes(&self, t: usize) -> bool {
        match &self.kind {
            Kind::Pass(p) => p.draws > 0 && (p.rts.iter().any(|r| id(r) == t) || (p.depth.as_ref().is_some_and(|d| id(d) == t) && !p.depth_ro)),
            Kind::ClearRtv(x) | Kind::ClearDsv(x, _) | Kind::Written(x) | Kind::Upscaled(x) => id(x) == t,
            Kind::Srv(_) => false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DepthCut {
    /// Snapshot with the scene (nothing writes the depth between its last scene pass and the scene cut).
    WithScene,
    /// After the list holding the m-th pass that has it as depth attachment.
    AfterPass(u32),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct SceneRule {
    /// Texture identity (0 with `bb`: any back buffer).
    tex: usize,
    bb: bool,
    k: u32,
    /// Right after the k-th pass into it, inside its list (a copy recorded into the stream), not after the list.
    mid: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct DepthRule {
    tex: usize,
    cut: DepthCut,
}

/// What one frame's bindings say (research/stereo.md §2). Arcs keep the game's textures alive while used.
#[derive(Clone, Default)]
pub struct Roles {
    pub depth: Option<Tex>,
    /// From the depth's clear value this frame: 0.0 = reversed Z, 1.0 = standard. None: not cleared.
    pub depth_reversed: Option<bool>,
    pub scene: Option<Tex>,
    /// The scene is the back buffer after its first list (no UI layer): sfstereo-style snapshot.
    pub scene_bb: bool,
    /// UI layer, unchanged since its last UI draw (sample it at present).
    pub ui: Option<Tex>,
    /// Event indices (into the frame's events): last depth-tested pass, first and last UI pass, first
    /// back-buffer pass. For `sbs`: scene draws are the ones before `ui_first` (or `bb_pass`).
    pub depth_pass: Option<usize>,
    pub ui_first: Option<usize>,
    pub ui_last: Option<usize>,
    pub bb_pass: Option<usize>,
    pub lists: u32,
    scene_rule: Option<SceneRule>,
    depth_rule: Option<DepthRule>,
    scene_ok: bool,
    depth_ok: bool,
}

impl Roles {
    pub fn kind(&self) -> &'static str {
        match (&self.ui, self.scene_bb) {
            (Some(_), _) => "layer",
            (None, true) => "bb-snapshot",
            _ => "none",
        }
    }
}

/// A snapshot to take after a list: (source, which slot).
pub struct Snap {
    pub scene: Option<Tex>,
    pub depth: Option<Tex>,
    /// Mid-list scene snapshot (SceneRule::mid): (byte offset in the list, source handle, snapshot texture handle).
    /// Queue::submit records a copy there into the list's stream; `scene` is then left to it.
    pub mid: Option<(usize, u64, u64)>,
}

#[derive(Default)]
struct Frame {
    evs: Vec<Ev>,
    lists: u32,
    scene_writes: u32,
    depth_passes: u32,
    scene_done: Option<SceneRule>,
    depth_done: Option<DepthRule>,
}

#[derive(Default)]
struct State {
    frame: Frame,
    plan: (Option<SceneRule>, Option<DepthRule>),
    scene_snap: Option<Mtl<ProtocolObject<dyn MTLTexture>>>,
    depth_snap: Option<Mtl<ProtocolObject<dyn MTLTexture>>>,
    /// The mid-list scene snapshot's target as a layer texture and its handle (a copy record names it); its Metal
    /// texture is `scene_snap` then. Replaced ones stay registered (a size change is rare).
    scene_mid: Option<(Tex, u64)>,
    /// Replaced snapshot textures, kept until no command buffer can still use them (presents counted).
    retired: Vec<(u64, Mtl<ProtocolObject<dyn MTLTexture>>)>,
    presents: u64,
    /// M4DX_STEREO_LOG: [scene, depth] x [ok, not taken, taken elsewhere] since the last report.
    snap_stats: [[u32; 3]; 2],
    /// Present of the last frame whose [scene, depth] snapshot was confirmed (hold, below).
    ok_at: [u64; 2],
    logged: u32,
    last_kind: &'static str,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
/// The presenting queue (`Queue` pointer); 0 = off.
static QUEUE: AtomicUsize = AtomicUsize::new(0);

/// `M4DX_STEREO_CUT_QUEUES=all`: the frame is every queue's lists in submission order, not only the presenting
/// queue's. For games that render on one queue and only copy the result to the back buffer on another
/// (Satisfactory, 2026-12-16: one copy per frame on the presenting queue). Snapshots go on the submitting queue.
fn all_queues() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_STEREO_CUT_QUEUES").is_ok_and(|v| v == "all"))
}

/// Turns the cut on for the queue that presents (Swapchain::create with the SBS output on).
pub fn set_queue(q: usize) {
    *STATE.lock().unwrap() = Some(State::default());
    QUEUE.store(q, Ordering::Relaxed);
    crate::stereo::set_hook(crate::stereo::HOOK_CUT, true);
    eprintln!("m4dx: stereo: UI cut on (presenting queue {q:#x})");
}

fn read<T: Copy>(rec: &[u8]) -> Option<T> {
    (rec.len() >= size_of::<T>()).then(|| unsafe { std::ptr::read_unaligned(rec.as_ptr() as *const T) })
}

fn tex(h: u64) -> Option<Tex> {
    if h == 0 {
        return None;
    }
    unsafe { crate::handles::texture(h) }
}

/// Appends one list's events.
fn scan(evs: &mut Vec<Ev>, list: u32, mut bytes: &[u8]) {
    let total = bytes.len();
    let mut off: usize;
    let mut cur: Option<Pass> = None;
    let flush = |evs: &mut Vec<Ev>, cur: &mut Option<Pass>, off: usize| {
        if let Some(p) = cur.take() {
            if p.draws > 0 {
                evs.push(Ev { list, kind: Kind::Pass(Pass { end: off as u32, ..p.clone() }) });
            }
            // Same targets stay bound: keep counting into a new pass entry.
            *cur = Some(Pass { draws: 0, ..p });
        }
    };
    while let Some(h) = read::<wire::m4dx_cmd_header>(bytes) {
        let size = h.size as usize;
        if size < size_of::<wire::m4dx_cmd_header>() || size > bytes.len() {
            break;
        }
        let rec = &bytes[..size];
        off = total - bytes.len();
        bytes = &bytes[size..];
        match h.op as u32 {
            wire::M4DX_OP_SET_RENDER_TARGETS => {
                let Some(c) = read::<wire::m4dx_cmd_set_render_targets>(rec) else { continue };
                flush(evs, &mut cur, off);
                let n = c.count.min(8) as usize;
                let rts = (0..n).filter_map(|i| tex(c.rt[i].texture)).collect();
                let rt_h = (0..n).filter(|&i| tex(c.rt[i].texture).is_some()).map(|i| c.rt[i].texture).collect();
                let depth = if c.has_depth & 1 != 0 { tex(c.depth.texture) } else { None };
                cur = Some(Pass { rts, depth, depth_ro: c.has_depth & 2 != 0, draws: 0, rt_h, end: 0 });
            }
            wire::M4DX_OP_DRAW | wire::M4DX_OP_DRAW_INDEXED | wire::M4DX_OP_EXECUTE_INDIRECT => {
                if let Some(p) = cur.as_mut() {
                    p.draws += 1;
                }
            }
            wire::M4DX_OP_COPY_TEXTURE => {
                let Some(c) = read::<wire::m4dx_cmd_copy_texture>(rec) else { continue };
                flush(evs, &mut cur, off);
                if let Some(t) = tex(c.dst) {
                    evs.push(Ev { list, kind: Kind::Written(t) });
                }
            }
            wire::M4DX_OP_RESOLVE => {
                let Some(c) = read::<wire::m4dx_cmd_resolve>(rec) else { continue };
                flush(evs, &mut cur, off);
                if let Some(t) = tex(c.dst) {
                    evs.push(Ev { list, kind: Kind::Written(t) });
                }
            }
            wire::M4DX_OP_UPSCALE => {
                // DLSS via M4DX's nvngx (MetalFX): the output is written outside any pass, like a copy.
                let Some(c) = read::<wire::m4dx_cmd_upscale>(rec) else { continue };
                flush(evs, &mut cur, off);
                if let Some(t) = tex(c.output) {
                    evs.push(Ev { list, kind: Kind::Upscaled(t) });
                }
            }
            wire::M4DX_OP_CLEAR_RTV => {
                let Some(c) = read::<wire::m4dx_cmd_clear_rtv>(rec) else { continue };
                flush(evs, &mut cur, off);
                if let Some(t) = tex(c.texture) {
                    evs.push(Ev { list, kind: Kind::ClearRtv(t) });
                }
            }
            wire::M4DX_OP_CLEAR_DSV => {
                let Some(c) = read::<wire::m4dx_cmd_clear_dsv>(rec) else { continue };
                flush(evs, &mut cur, off);
                if let Some(t) = tex(c.texture) {
                    let v = (c.flags & 1 != 0 && c.has_rect == 0).then_some(c.depth);
                    evs.push(Ev { list, kind: Kind::ClearDsv(t, v) });
                }
            }
            wire::M4DX_OP_BARRIER => {
                let Some(c) = read::<wire::m4dx_cmd_barrier>(rec) else { continue };
                const SRV: u32 = 0x40 | 0x80;
                if c.texture != 0 && c.state_after & SRV != 0 && c.state_before & SRV == 0 {
                    flush(evs, &mut cur, off);
                    if let Some(t) = tex(c.texture) {
                        evs.push(Ev { list, kind: Kind::Srv(t) });
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(p) = cur.take() {
        if p.draws > 0 {
            evs.push(Ev { list, kind: Kind::Pass(Pass { end: total as u32, ..p }) });
        }
    }
}

/// Queue::submit on the presenting queue (stereo on): records the lists and returns where to snapshot,
/// as (index into `lists`, what). None: nothing to do in this call.
pub fn on_submit(queue: usize, lists: &[wire::m4dx_cmd_list]) -> Option<Vec<(usize, Snap)>> {
    let q = QUEUE.load(Ordering::Relaxed);
    if q == 0 || (q != queue && !all_queues()) {
        return None;
    }
    let mut g = STATE.lock().unwrap();
    let st = g.as_mut()?;
    let (scene_rule, depth_rule) = st.plan;
    let depths = DEPTHS.lock().unwrap().clone();
    let is_depth = |d: &Tex| depth_rule.is_some_and(|r| id(d) == r.tex || depths.contains(&id(d)));
    let mut out: Vec<(usize, Snap)> = Vec::new();
    for (i, l) in lists.iter().enumerate() {
        if l.data == 0 || l.size == 0 {
            continue;
        }
        let bytes = unsafe { std::slice::from_raw_parts(l.data as *const u8, l.size as usize) };
        let f = &mut st.frame;
        if f.evs.len() > 1 << 18 {
            // No present ends the frames (a swapchain that isn't presented): don't grow without bound.
            *f = Frame::default();
        }
        let start = f.evs.len();
        let list = f.lists;
        f.lists += 1;
        scan(&mut f.evs, list, bytes);
        if crate::stereo_near::enabled() {
            crate::stereo_near::scan_list(bytes, depth_rule.map_or(0, |r| r.tex));
        }
        let mut snap = Snap { scene: None, depth: None, mid: None };
        for e in &f.evs[start..] {
            let Kind::Pass(p) = &e.kind else { continue };
            if let Some(r) = scene_rule {
                if f.scene_done.is_none() {
                    let hit = p.rts.iter().position(|t| if r.bb { t.is_back_buffer() } else { id(t) == r.tex });
                    if let Some(j) = hit {
                        f.scene_writes += 1;
                        if f.scene_writes == r.k {
                            let t = &p.rts[j];
                            if r.mid {
                                if let (Some(&h), Some(dst)) = (p.rt_h.get(j), mid_target(&mut st.scene_mid, &mut st.scene_snap, &mut st.retired, st.presents, t)) {
                                    snap.mid = Some((p.end as usize, h, dst));
                                    snap.scene = Some(t.clone());
                                }
                            } else {
                                snap.scene = Some(t.clone());
                            }
                        }
                    }
                }
            }
            if let (Some(r), Some(d)) = (depth_rule, p.depth.as_ref()) {
                if f.depth_done.is_none() && is_depth(d) {
                    f.depth_passes += 1;
                    if r.cut == DepthCut::AfterPass(f.depth_passes) {
                        snap.depth = Some(d.clone());
                    }
                }
            }
        }
        if snap.scene.is_some() {
            f.scene_done = scene_rule;
            if depth_rule.is_some_and(|r| r.cut == DepthCut::WithScene && f.depth_done.is_none()) {
                // The depth role's texture, as last bound this frame.
                snap.depth = f.evs.iter().rev().find_map(|e| match &e.kind {
                    Kind::Pass(p) => p.depth.as_ref().filter(|d| is_depth(d)).cloned(),
                    _ => None,
                });
            }
        }
        if let (Some(d), Some(r)) = (snap.depth.as_ref(), depth_rule) {
            // Recorded with the texture actually snapshotted: end_frame compares it with this frame's analysis.
            f.depth_done = Some(DepthRule { tex: id(d), ..r });
        }
        if snap.scene.is_some() || snap.depth.is_some() {
            out.push((i, snap));
        }
    }
    (!out.is_empty()).then_some(out)
}

trait BackBuffer {
    fn is_back_buffer(&self) -> bool;
}
impl BackBuffer for Tex {
    fn is_back_buffer(&self) -> bool {
        BACK.lock().unwrap().contains(&id(self))
    }
}
/// The depth role's textures of the last frames: engines that ping-pong their scene depth (UE: this frame's and the
/// previous frame's, for temporal effects) bind the other one each frame, so the plan made from the last frame must
/// accept any of them.
static DEPTHS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
/// The presenting swapchain's back buffers (identities), refreshed at every present.
static BACK: Mutex<Vec<usize>> = Mutex::new(Vec::new());
/// M4DX_STEREO_CUT_QUEUES=all: the back buffer's stand-ins seen lately (`analyze`), added to BACK at every present.
static PROXIES: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// A private copy texture shaped like `src` (level 0, one slice).
fn snap_texture(src: &Texture) -> Option<Mtl<ProtocolObject<dyn MTLTexture>>> {
    let d = MTLTextureDescriptor::new();
    d.setTextureType(MTLTextureType::Type2D);
    d.setPixelFormat(src.mtl.pixelFormat());
    unsafe {
        d.setWidth(src.width as usize);
        d.setHeight(src.height as usize);
    }
    d.setStorageMode(MTLStorageMode::Private);
    d.setUsage(MTLTextureUsage::ShaderRead);
    let t = src.device.mtl.newTextureWithDescriptor(&d)?;
    src.device.add_resident(ProtocolObject::from_ref(&*t));
    Some(Mtl(t))
}

/// `M4DX_STEREO_HOLD=0`: a frame without its snapshot gets none (flat), instead of the last one (up to 2 presents old).
fn hold_on() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_STEREO_HOLD").map_or(true, |v| v.trim() != "0"))
}

/// `M4DX_STEREO_MID_SNAP=0`: no mid-list scene snapshots (module doc: Hellblade's tonemap and UI in one list).
fn mid_snapshots() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_STEREO_MID_SNAP").map_or(true, |v| v.trim() != "0"))
}

/// The mid-list scene snapshot's target for `src` (made or remade to fit): its handle. `snap` becomes its Metal texture.
fn mid_target(
    mid: &mut Option<(Tex, u64)>,
    snap: &mut Option<Mtl<ProtocolObject<dyn MTLTexture>>>,
    retired: &mut Vec<(u64, Mtl<ProtocolObject<dyn MTLTexture>>)>,
    presents: u64,
    src: &Texture,
) -> Option<u64> {
    let ok = mid.as_ref().is_some_and(|(t, _)| t.width == src.width && t.height == src.height && t.mtl.pixelFormat() == src.mtl.pixelFormat());
    if !ok {
        let t = crate::stereo_sbs::make_twin(src)?;
        let h = crate::handles::into_handle(crate::handles::Object::Texture(t.clone()));
        if let Some(old) = snap.take() {
            retired.push((presents, old));
        }
        *snap = Some(Mtl(t.mtl.0.clone()));
        *mid = Some((t, h));
    }
    mid.as_ref().map(|(_, h)| *h)
}

fn fits(t: &Option<Mtl<ProtocolObject<dyn MTLTexture>>>, src: &Texture) -> bool {
    t.as_ref().is_some_and(|t| t.width() == src.width as usize && t.height() == src.height as usize && t.pixelFormat() == src.mtl.pixelFormat())
}

/// Copies the snapshot sources into the snapshot textures, in a command buffer of its own on `q`, ordered after
/// everything committed before it and before everything after it. Called by Queue::submit between two parts of
/// one ExecuteCommandLists call (queue state not locked).
pub fn snapshot(q: &crate::queue::Queue, s: &Snap) {
    let mut pairs: Vec<(Mtl<ProtocolObject<dyn MTLTexture>>, Mtl<ProtocolObject<dyn MTLTexture>>)> = Vec::new();
    {
        let mut g = STATE.lock().unwrap();
        let Some(st) = g.as_mut() else { return };
        let presents = st.presents;
        let scene = if s.mid.is_some() { &None } else { &s.scene };
        for (src, slot) in [(scene, 0), (&s.depth, 1)] {
            // Plain 2D textures only (an MSAA or array source would need a resolve or a slice choice).
            let Some(src) = src.as_ref().filter(|t| t.mtl.textureType() == MTLTextureType::Type2D) else { continue };
            let cur = if slot == 0 { &mut st.scene_snap } else { &mut st.depth_snap };
            if !fits(cur, src) {
                if let Some(old) = cur.take() {
                    st.retired.push((presents, old));
                }
                *cur = snap_texture(src);
            }
            if let Some(d) = cur.as_ref() {
                pairs.push((Mtl(src.mtl.0.clone()), Mtl(d.0.clone())));
            }
        }
    }
    if pairs.is_empty() {
        return;
    }
    let mut st = q.lock_now();
    let Some(cb) = q.begin(&mut st) else { return };
    if let Some(enc) = cb.computeCommandEncoder() {
        enc.barrierAfterQueueStages_beforeStages_visibilityOptions(MTLStages::All, MTLStages::Blit, MTL4VisibilityOptions::Device);
        for (src, dst) in &pairs {
            unsafe {
                enc.copyFromTexture_sourceSlice_sourceLevel_toTexture_destinationSlice_destinationLevel_sliceCount_levelCount(src, 0, 0, dst, 0, 0, 1, 1);
            }
        }
        enc.barrierAfterStages_beforeQueueStages_visibilityOptions(MTLStages::Blit, MTLStages::All, MTL4VisibilityOptions::Device);
        enc.endEncoding();
    }
    q.end_and_commit_span(&mut st, &cb, crate::stats::STEREO_SNAP_GPU);
}

/// What the compose gets at present.
pub struct FrameCut {
    pub roles: Roles,
    /// The scene snapshot, when this frame's roles confirm it was taken at the right place.
    pub scene_snap: Option<Mtl<ProtocolObject<dyn MTLTexture>>>,
    pub depth_snap: Option<Mtl<ProtocolObject<dyn MTLTexture>>>,
}

/// At present (before the present pass is encoded): analyses the frame that ends here, plans the next one and
/// returns what the compose may use. `back`: the swapchain's back buffers.
pub fn end_frame(back: &[Tex]) -> Option<FrameCut> {
    *BACK.lock().unwrap() = back.iter().map(id).chain(PROXIES.lock().unwrap().iter().copied()).collect();
    let mut g = STATE.lock().unwrap();
    let st = g.as_mut()?;
    st.presents += 1;
    let presents = st.presents;
    st.retired.retain(|(p, _)| presents < p + 8);
    let f = std::mem::take(&mut st.frame);
    let bb = back.first()?;
    let mut roles = analyze(&f.evs, bb.width, bb.height);
    roles.lists = f.lists;
    crate::stereo_near::end_frame(roles.depth_reversed);
    st.plan = (roles.scene_rule, roles.depth_rule);
    if let Some(r) = roles.depth_rule {
        let mut ds = DEPTHS.lock().unwrap();
        if !ds.contains(&r.tex) {
            ds.push(r.tex);
            let n = ds.len().saturating_sub(4);
            ds.drain(..n);
        }
    }
    let scene_ok = roles.scene_ok && roles.scene_rule.is_some() && f.scene_done == roles.scene_rule;
    let depth_ok = roles.depth_ok && roles.depth_rule.is_some() && f.depth_done == roles.depth_rule;
    // Hold: a frame whose snapshot was not taken at all (its rule unmet: Satisfactory now and then while walking) keeps
    // the last confirmed one, which its texture still holds, for up to 2 presents: otherwise reproject shows a flat
    // frame (a pop). A snapshot taken at a place this frame's analysis rejects may hold anything: not used.
    let hold = |ok: bool, taken: bool, at: u64| !ok && !taken && at != 0 && presents - at <= 2 && hold_on();
    // Not the back-buffer snapshot: the compose takes its difference to the final image as the UI, and an older frame
    // differs everywhere in motion.
    let scene_use = scene_ok || (!roles.scene_bb && hold(scene_ok, f.scene_done.is_some(), st.ok_at[0]));
    let depth_use = depth_ok || hold(depth_ok, f.depth_done.is_some(), st.ok_at[1]);
    if scene_ok {
        st.ok_at[0] = presents;
    }
    if depth_ok {
        st.ok_at[1] = presents;
    }
    // M4DX_STEREO_LOG: per 600 presents, how the snapshots fared (frames with a rule: ok / not taken / taken elsewhere).
    if std::env::var_os("M4DX_STEREO_LOG").is_some() {
        let c = &mut st.snap_stats;
        let tally = |c: &mut [u32; 3], has: bool, ok: bool, taken: bool| {
            if has {
                c[if ok { 0 } else if !taken { 1 } else { 2 }] += 1;
            }
        };
        tally(&mut c[0], roles.scene_rule.is_some(), scene_ok, f.scene_done.is_some());
        tally(&mut c[1], roles.depth_rule.is_some(), depth_ok, f.depth_done.is_some());
        if presents % 600 == 0 {
            eprintln!(
                "m4dx: stereo cut: last 600 presents: scene snapshot ok {} / not taken {} / taken elsewhere {}; depth ok {} / not taken {} / taken elsewhere {}",
                c[0][0], c[0][1], c[0][2], c[1][0], c[1][1], c[1][2]
            );
            *c = [[0; 3]; 2];
        }
    }
    let kind = roles.kind();
    if (st.logged < 8 && (kind != st.last_kind || st.logged == 0)) || presents % 3600 == 0 {
        st.logged += 1;
        let dim = |t: &Option<Tex>| {
            t.as_ref().map(|t| format!("{}x{} f{} mtl{} {:#x}", t.width, t.height, t.dxgi_format, t.mtl.pixelFormat().0, id(t))).unwrap_or_else(|| "-".into())
        };
        eprintln!(
            "m4dx: stereo cut (present {presents}, {} lists): {kind}; scene {} k={:?} snap {}; depth {} {:?} reversed {:?} snap {}; ui {}",
            f.lists,
            if roles.scene_bb { "back buffer".to_string() } else { dim(&roles.scene) },
            roles.scene_rule.map(|r| r.k),
            if scene_ok { "ok" } else { "no" },
            dim(&roles.depth),
            roles.depth_rule.map(|r| r.cut),
            roles.depth_reversed,
            if depth_ok { "ok" } else { "no" },
            dim(&roles.ui)
        );
    }
    st.last_kind = kind;
    // M4DX_STEREO_CUT_FRAMES=<n>[@<from>]: one line per present for n presents from present <from> (default 2000; lists, back-buffer passes and
    // their lists, kind, snapshot rules met), to see how a game's frames fall between presents.
    // `<n>@<from>` starts at present <from>.
    static FRAMES: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    let (nf, from) = *FRAMES.get_or_init(|| {
        let v = std::env::var("M4DX_STEREO_CUT_FRAMES").unwrap_or_default();
        let (n, f) = v.split_once('@').unwrap_or((&v, "2000"));
        (n.trim().parse().unwrap_or(0), f.trim().parse().unwrap_or(2000))
    });
    if nf != 0 && (from..from + nf).contains(&(presents as u64)) {
        let bbp: Vec<String> = f
            .evs
            .iter()
            .filter_map(|e| match &e.kind {
                Kind::Pass(p) if p.rts.iter().any(|t| back.iter().any(|b| id(b) == id(t))) => Some(format!("l{}d{}", e.list, p.draws)),
                _ => None,
            })
            .collect();
        eprintln!(
            "m4dx: stereo cut frame {presents}: {} lists, {} events, bb passes [{}], kind {kind}, scene_done {:?} depth_done {:?} plan scene {:?}",
            f.lists,
            f.evs.len(),
            bbp.join(" "),
            f.scene_done.map(|r| r.k),
            f.depth_done.map(|r| r.cut),
            roles.scene_rule.map(|r| r.k)
        );
    }
    // M4DX_STEREO_CUT_DUMP=<present>: log that frame's events once (pass order, targets, depth), for new games.
    static DUMP: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    // "log": every frame the cut log prints on its 3600-present cadence that has a full frame's lists (in-game).
    let dump = *DUMP.get_or_init(|| {
        std::env::var("M4DX_STEREO_CUT_DUMP").ok().and_then(|v| if v.trim() == "log" { Some(u64::MAX) } else { v.parse().ok() }).unwrap_or(0)
    });
    if dump != 0 && (presents as u64 == dump || (dump == u64::MAX && presents % 3600 == 0 && f.evs.len() >= 40)) {
        let d = |t: &Tex| format!("{}x{}f{}:{:x}", t.width, t.height, t.dxgi_format, id(t) & 0xfffff);
        for (i, e) in f.evs.iter().enumerate() {
            let k = match &e.kind {
                Kind::Pass(p) => format!(
                    "pass draws {} rts [{}] depth {}{}",
                    p.draws,
                    p.rts.iter().map(|t| if back.iter().any(|b| id(b) == id(t)) { format!("BB:{}", d(t)) } else { d(t) }).collect::<Vec<_>>().join(" "),
                    p.depth.as_ref().map(d).unwrap_or_else(|| "-".into()),
                    if p.depth_ro { " ro" } else { "" }
                ),
                Kind::ClearRtv(t) => format!("clear_rtv {}", d(t)),
                Kind::ClearDsv(t, v) => format!("clear_dsv {} {:?}", d(t), v),
                Kind::Written(t) => format!("written {}", d(t)),
                Kind::Upscaled(t) => format!("upscaled {}", d(t)),
                Kind::Srv(t) => format!("srv {}", d(t)),
            };
            eprintln!("m4dx: stereo cut dump (present {presents}) #{i} list {}: {k}", e.list);
        }
    }
    Some(FrameCut {
        scene_snap: if scene_use { st.scene_snap.as_ref().map(|t| Mtl(t.0.clone())) } else { None },
        depth_snap: if depth_use { st.depth_snap.as_ref().map(|t| Mtl(t.0.clone())) } else { None },
        roles,
    })
}

/// DXGI colour formats with three colour channels (float or unorm).
fn rgb_format(f: u32) -> bool {
    matches!(f, 1 | 2 | 9 | 10 | 11 | 23 | 24 | 26 | 27 | 28 | 29 | 87 | 88 | 90 | 91 | 92 | 93)
}

/// ... and an alpha channel of 8 bits or more (a UI layer's coverage).
fn alpha_format(f: u32) -> bool {
    matches!(f, 1 | 2 | 9 | 10 | 11 | 27 | 28 | 29 | 87 | 90 | 91)
}

/// The analysis of one frame's events (module doc). `bw`x`bh`: the back buffer (one eye).
pub fn analyze(evs: &[Ev], bw: u32, bh: u32) -> Roles {
    let mut r = Roles::default();
    let mut back = BACK.lock().unwrap().clone();
    let pass = |i: usize| match &evs[i].kind {
        Kind::Pass(p) => Some(p),
        _ => None,
    };
    // M4DX_STEREO_CUT_QUEUES=all: a frame that never renders into the back buffer, only copies into it
    // (Satisfactory: scene, tonemap and UI in a full-size target of the back buffer's format, then a copy).
    // The last pass target like that before the copy stands in for the back buffer, here and in the next
    // frame's snapshot rules (BACK, refreshed at every present).
    if all_queues() && !(0..evs.len()).any(|i| pass(i).is_some_and(|p| p.rts.iter().any(|t| back.contains(&id(t))))) {
        let copy = evs.iter().rposition(|e| matches!(&e.kind, Kind::Written(t) if back.contains(&id(t))));
        if let Some(Kind::Written(b)) = copy.map(|w| &evs[w].kind) {
            let proxy = (0..copy.unwrap()).rev().find_map(|i| {
                pass(i)?.rts.iter().find(|t| t.width == b.width && t.height == b.height && t.dxgi_format == b.dxgi_format).cloned()
            });
            if let Some(px) = proxy {
                back.push(id(&px));
                BACK.lock().unwrap().push(id(&px));
                // Games may rotate several such targets (one per swapchain buffer): keep the last few.
                let mut ps = PROXIES.lock().unwrap();
                if !ps.contains(&id(&px)) {
                    ps.push(id(&px));
                    let n = ps.len().saturating_sub(4);
                    ps.drain(..n);
                }
            }
        }
    }
    let is_bb = |t: &Tex| back.contains(&id(t));
    let full = |t: &Texture| {
        let (a, b) = (t.width as f64 / t.height.max(1) as f64, bw as f64 / bh.max(1) as f64);
        (a / b - 1.0).abs() < 0.02 && t.width * 2 >= bw
    };
    let bb_pass = (0..evs.len()).find(|&i| pass(i).is_some_and(|p| p.rts.iter().any(is_bb)));
    r.bb_pass = bb_pass;
    let end = bb_pass.unwrap_or(evs.len());

    // UI layer: a target cleared after some depth-tested pass, then drawn into (2+ draws) without a
    // render-size depth attachment before the first back-buffer pass.
    let depth_pass = |i: usize| pass(i).is_some_and(|p| p.depth.as_ref().is_some_and(|d| full(d)));
    let last_depth_before = |e: usize| (0..e).rev().find(|&i| depth_pass(i));
    let first_depth = (0..end).find(|&i| depth_pass(i));
    let mut best: Option<(u32, usize, usize, Tex)> = None; // (draws, first, last, U)
    let upscaled: Vec<(u32, u32)> = evs.iter().filter_map(|e| if let Kind::Upscaled(t) = &e.kind { Some((t.width, t.height)) } else { None }).collect();
    for c in first_depth.map_or(end, |d| d + 1)..end {
        let Kind::ClearRtv(t) = &evs[c].kind else { continue };
        if is_bb(t) || !alpha_format(t.dxgi_format) || !full(t) {
            continue;
        }
        let (mut draws, mut first, mut last, mut ok) = (0u32, usize::MAX, 0usize, true);
        for i in c + 1..end {
            if let Some(p) = pass(i).filter(|p| p.rts.first().is_some_and(|x| id(x) == id(t))) {
                ok &= !depth_pass(i);
                draws += p.draws;
                first = first.min(i);
                last = i;
            } else if evs[i].writes(id(t)) {
                break; // cleared again or written another way: a different use from here on
            }
        }
        // The UI is drawn last: of several such targets (HZD: text at eye size, then the whole UI at render
        // size, which takes the text in), the one drawn latest.
        // One draw is enough for a layer of the DLSS output's size in a frame with an upscale (HZD with DLSS draws its
        // whole UI in one draw at output size); otherwise 2+, which keeps single full-screen post passes out.
        let min_draws = if upscaled.iter().any(|(w, h)| *w == t.width && *h == t.height) { 1 } else { 2 };
        if ok && draws >= min_draws && best.as_ref().is_none_or(|b| last >= b.2) {
            best = Some((draws, first, last, t.clone()));
        }
    }
    // The UI layer must stay as its last UI draw left it until present.
    let best = best.filter(|(_, _, last, u)| !(last + 1..evs.len()).any(|i| evs[i].writes(id(u))));
    let ui_first = best.as_ref().map(|b| b.1);
    let l = last_depth_before(ui_first.unwrap_or(end));
    r.depth_pass = l;

    // Scene.
    let mut scene_last: Option<(usize, Tex)> = None;
    if let (Some((_, first, last, u)), Some(l)) = (&best, l) {
        let consumer = (last + 1..evs.len()).find(|&i| pass(i).is_some_and(|p| !p.rts.iter().any(|x| id(x) == id(u))));
        // Written up to the pass that composites the UI, not only before the UI's first draw: with DLSS the UI is drawn
        // before the upscale, and the scene is the upscaled (and sharpened) image the UI is composited over (HZD).
        // The window ends at the back-buffer pass (the composite), not at the first pass after the UI: HZD sharpens the
        // DLSS output in a pass of its own between the UI and the composite.
        let scene_end = bb_pass.filter(|&b| b > *last).or(consumer).unwrap_or(*first).max(*first);
        let written_between = |t: &Tex| (l + 1..scene_end).rev().find(|&i| pass(i).is_some_and(|p| p.rts.iter().any(|x| id(x) == id(t))));
        let mut cands: Vec<(u64, usize, Tex)> = Vec::new();
        for i in last + 1..scene_end.max(consumer.unwrap_or(last + 1)) {
            if let Kind::Srv(t) = &evs[i].kind {
                if id(t) != id(u) && !is_bb(t) && rgb_format(t.dxgi_format) {
                    if let Some(w) = written_between(t) {
                        cands.push((t.width as u64 * t.height as u64, w, t.clone()));
                    }
                }
            }
        }
        scene_last = cands.into_iter().max_by_key(|c| (c.0, c.1)).map(|c| (c.1, c.2));
        if scene_last.is_none() {
            // The last colour target written before the UI.
            scene_last = (l + 1..*first).rev().find_map(|i| {
                let p = pass(i)?;
                let t = p.rts.iter().filter(|t| id(t) != id(u) && !is_bb(t) && rgb_format(t.dxgi_format) && full(t)).max_by_key(|t| t.width * t.height)?;
                Some((i, t.clone()))
            });
        }
        if scene_last.is_some() {
            r.ui = Some(u.clone());
            r.ui_first = Some(*first);
            r.ui_last = Some(*last);
        }
    }
    if let Some((s, t)) = &scene_last {
        let k = (0..=*s).filter(|&i| pass(i).is_some_and(|p| p.rts.iter().any(|x| id(x) == id(t)))).count() as u32;
        // A snapshot is taken at the end of the list: nothing may write the scene later in that list.
        r.scene_ok = !(s + 1..evs.len()).any(|i| evs[i].list == evs[*s].list && evs[i].writes(id(t)));
        r.scene_rule = Some(SceneRule { tex: id(t), bb: false, k, mid: false });
        r.scene = Some(t.clone());
    } else if let Some(b) = bb_pass {
        // No UI layer: the back buffer after the first list that writes it, if a later list writes it too
        // (sfstereo's ui_snap_bind; the compose takes the difference to the final image as the UI).
        let first_list = evs[b].list;
        let later = (b + 1..evs.len()).any(|i| evs[i].list != first_list && pass(i).is_some_and(|p| p.rts.iter().any(is_bb)));
        // Or, without a later list, if a later pass of the same list writes it: the back buffer right after its first
        // pass (Hellblade: tonemap, then the UI, in one list), by a copy recorded into the list there.
        let mid = !later && mid_snapshots() && (b + 1..evs.len()).any(|i| evs[i].list == first_list && pass(i).is_some_and(|p| p.rts.iter().any(is_bb)));
        if mid {
            r.scene_bb = true;
            r.scene_ok = true;
            r.scene_rule = Some(SceneRule { tex: 0, bb: true, k: 1, mid: true });
            if let Some(Kind::Pass(p)) = evs.get(b).map(|e| &e.kind) {
                r.scene = p.rts.iter().find(|t| is_bb(t)).cloned();
            }
        }
        if later {
            let k = (b..evs.len()).filter(|&i| evs[i].list == first_list && pass(i).is_some_and(|p| p.rts.iter().any(is_bb))).count() as u32;
            r.scene_bb = true;
            r.scene_ok = true;
            r.scene_rule = Some(SceneRule { tex: 0, bb: true, k, mid: false });
            if let Some(Kind::Pass(p)) = evs.get(b).map(|e| &e.kind) {
                r.scene = p.rts.iter().find(|t| is_bb(t)).cloned();
            }
        }
    }

    // Depth.
    if let Some(l) = l {
        let d = pass(l).and_then(|p| p.depth.clone()).unwrap();
        let did = id(&d);
        let m = (0..=l).filter(|&i| pass(i).is_some_and(|p| p.depth.as_ref().is_some_and(|x| id(x) == did))).count() as u32;
        r.depth_reversed = (0..l).rev().find_map(|i| match &evs[i].kind {
            Kind::ClearDsv(t, Some(v)) if id(t) == did => Some(*v < 0.5),
            _ => None,
        });
        // With the scene when nothing writes the depth from its last pass to the end of the scene's list.
        let scene_end = scene_last.as_ref().map(|(s, _)| evs[*s].list).or_else(|| r.scene_bb.then(|| evs[bb_pass.unwrap()].list));
        let reused_before = |list: u32| (l + 1..evs.len()).any(|i| evs[i].list <= list && evs[i].writes(did));
        let cut = match scene_end {
            Some(sl) if sl >= evs[l].list && !reused_before(sl) => DepthCut::WithScene,
            _ => DepthCut::AfterPass(m),
        };
        r.depth_ok = match cut {
            DepthCut::WithScene => r.scene_ok,
            DepthCut::AfterPass(_) => !reused_before(evs[l].list),
        };
        r.depth_rule = Some(DepthRule { tex: did, cut });
        r.depth = Some(d);
    }
    r
}
