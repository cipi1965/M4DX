// SPDX-License-Identifier: LGPL-3.0-or-later
//! M4DX_OP_UPSCALE: DLSS Super Resolution calls (recorded by M4DX's nvngx.dll, src/nvngx) run on Metal's temporal scaler
//! (MetalFX, MTL4FXTemporalScaler) in the command buffer being encoded.
//!
//! One scaler per NGX feature instance (its temporal history), rebuilt when the formats or sizes change. Textures whose
//! usage the scaler can't take (M4DX leaves ShaderWrite out of textures it compresses, M4DX_RT_COMPRESS) go through a
//! scratch texture with the right usage: inputs copied in before, the output copied out after.
//!
//! Conventions that differ between DLSS and MetalFX are knobs until settled on real frames:
//! `M4DX_FX_JITTER=<sx>,<sy>` and `M4DX_FX_MV=<sx>,<sy>` multiply the jitter and the motion-vector scale (default 1,1).
//! `M4DX_FX_MASK=1` passes the game's "bias current colour" mask on as MetalFX's reactive mask: both mean 1 = the current picture
//! instead of the history. Off until measured in games. `M4DX_FX_DUMP=<folder>`: fx_dump.rs.
//! `M4DX_FX=0` skips the upscale (the output keeps what it had: a diagnostic).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, ProtocolObject};
use objc2_metal::*;

use crate::device::{Device, Texture};
use crate::handles;
use crate::wire;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Key {
    color: MTLPixelFormat,
    depth: MTLPixelFormat,
    motion: MTLPixelFormat,
    output: MTLPixelFormat,
    in_w: u32,
    in_h: u32,
    out_w: u32,
    out_h: u32,
    flags: u32,
    /// The game renders into a subrect smaller than in_w x in_h (DLSS Render.Subrect / dynamic resolution): MetalFX's
    /// input-content mode, which costs more, only then (`M4DX_FX_DYNAMIC=1` forces it on, `=0` off).
    dynamic: bool,
    /// The reactive mask's format, `Invalid` without one.
    mask: MTLPixelFormat,
}

struct Scaler {
    key: Key,
    obj: Arc<Obj>,
    usage: [MTLTextureUsage; 5], // color, depth, motion, output, mask
    scratch: [Option<Arc<Scratch>>; 5],
}

/// MetalFX's scaler with its history textures.
struct Obj(Retained<AnyObject>);
unsafe impl Send for Obj {}
unsafe impl Sync for Obj {}

/// How many scalers exist (tests).
static LIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl Drop for Obj {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

struct Scratch(Arc<Device>, Retained<ProtocolObject<dyn MTLTexture>>);
unsafe impl Send for Scratch {}
unsafe impl Sync for Scratch {}

impl Drop for Scratch {
    fn drop(&mut self) {
        self.0.remove_resident(ProtocolObject::from_ref(&*self.1));
    }
}

/// What an encoded upscale uses. Metal 4 command buffers keep nothing alive: the caller holds this until the GPU is done, also when the
/// feature is released or its scaler replaced meanwhile.
#[allow(dead_code)] // only held
pub struct InUse(Arc<Obj>, [Option<Arc<Scratch>>; 5]);

/// Features the app has released. Their numbers don't come again (nvngx counts up).
static RELEASED: Mutex<std::collections::BTreeSet<u64>> = Mutex::new(std::collections::BTreeSet::new());

/// M4DX_CALL_UPSCALE_RELEASE.
pub fn release(feature: u64) {
    RELEASED.lock().unwrap().insert(feature);
    let old = SCALERS.lock().unwrap().as_mut().and_then(|m| m.remove(&feature));
    drop(old); // outside the lock
}

#[cfg(test)]
pub fn live() -> usize {
    LIVE.load(std::sync::atomic::Ordering::Relaxed)
}

static SCALERS: Mutex<Option<HashMap<u64, Scaler>>> = Mutex::new(None);

fn pair(var: &str) -> (f32, f32) {
    std::env::var(var)
        .ok()
        .and_then(|v| {
            let mut it = v.split(',').map(|x| x.trim().parse::<f32>().ok());
            Some((it.next()??, it.next()??))
        })
        .unwrap_or((1.0, 1.0))
}

fn knobs() -> &'static ((f32, f32), (f32, f32), bool) {
    static K: OnceLock<((f32, f32), (f32, f32), bool)> = OnceLock::new();
    K.get_or_init(|| (pair("M4DX_FX_JITTER"), pair("M4DX_FX_MV"), std::env::var("M4DX_FX").map_or(true, |v| v.trim() != "0")))
}

/// MetalFX's auto exposure stays off by default, even when the game asks DLSS for auto exposure: MetalFX then uses the
/// game's exposure texture if it sends one, else 1.0, with DLSS.Pre.Exposure. MetalFX's own estimate moves from frame
/// to frame as the view swings between sky and ground, and its history weighting follows it, so thin content (grass,
/// leaves) brightens and darkens while the camera turns. Satisfactory (flags 0x49), recorded camera sweep, mean
/// frame-to-frame luma change in the grass band: 0.83 with MetalFX auto exposure, 0.24 without, the same as D3DMetal's
/// bridge (0.24) and no upscaling (0.24); M2 Pro, 2026-12-20. `M4DX_FX_AUTO_EXPOSURE=1`: on whenever the game asks.
/// Read once.
fn auto_exposure(flags: u32) -> u32 {
    static V: OnceLock<bool> = OnceLock::new();
    if *V.get_or_init(|| std::env::var("M4DX_FX_AUTO_EXPOSURE").is_ok_and(|v| v.trim() == "1")) {
        flags
    } else {
        flags & !wire::M4DX_UPSCALE_AUTO_EXPOSURE
    }
}

/// M4DX_FX_MASK=1. Read once.
fn mask_on() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_FX_MASK").is_ok_and(|v| v.trim() == "1"))
}

/// A mask the scaler can take: one value per input pixel.
fn mask_fits(mask: (u32, u32), input: (u32, u32), format: MTLPixelFormat) -> bool {
    mask == input
        && matches!(
            format,
            MTLPixelFormat::R8Unorm | MTLPixelFormat::R16Unorm | MTLPixelFormat::R16Float | MTLPixelFormat::R32Float | MTLPixelFormat::RGBA8Unorm | MTLPixelFormat::RG8Unorm
        )
}

pub fn warn(e: &str) {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
        eprintln!("m4dx: upscale: {e}");
    }
}

fn compiler(device: &Device) -> Option<&'static Retained<AnyObject>> {
    struct C(Option<Retained<AnyObject>>);
    unsafe impl Send for C {}
    unsafe impl Sync for C {}
    static COMP: OnceLock<C> = OnceLock::new();
    COMP.get_or_init(|| {
        let Some(cls) = AnyClass::get(c"MTL4CompilerDescriptor") else { return C(None) };
        let desc: Retained<AnyObject> = unsafe { msg_send![cls, new] };
        let mut err: *mut AnyObject = std::ptr::null_mut();
        let c: Option<Retained<AnyObject>> = unsafe { msg_send![&*device.mtl, newCompilerWithDescriptor: &*desc, error: &mut err] };
        if c.is_none() {
            eprintln!("m4dx: upscale: no MTL4Compiler");
        }
        C(c)
    })
    .0
    .as_ref()
}

fn make_scaler(device: &Device, k: &Key) -> Result<Scaler, &'static str> {
    let cls = AnyClass::get(c"MTLFXTemporalScalerDescriptor").ok_or("MetalFX not available")?;
    let ok: Bool = unsafe { msg_send![cls, supportsMetal4FX: &*device.mtl] };
    if !ok.as_bool() {
        return Err("MetalFX for Metal 4 not supported on this device");
    }
    let d: Retained<AnyObject> = unsafe { msg_send![cls, new] };
    let flag = |f: u32| Bool::new(k.flags & f != 0);
    unsafe {
        let _: () = msg_send![&*d, setColorTextureFormat: k.color];
        let _: () = msg_send![&*d, setDepthTextureFormat: k.depth];
        let _: () = msg_send![&*d, setMotionTextureFormat: k.motion];
        let _: () = msg_send![&*d, setOutputTextureFormat: k.output];
        let _: () = msg_send![&*d, setInputWidth: k.in_w as usize];
        let _: () = msg_send![&*d, setInputHeight: k.in_h as usize];
        let _: () = msg_send![&*d, setOutputWidth: k.out_w as usize];
        let _: () = msg_send![&*d, setOutputHeight: k.out_h as usize];
        let _: () = msg_send![&*d, setAutoExposureEnabled: flag(wire::M4DX_UPSCALE_AUTO_EXPOSURE)];
        let _: () = msg_send![&*d, setRequiresSynchronousInitialization: Bool::YES];
        // Dynamic resolution: this frame's input size may be below the feature's (DLSS render subrect). Only when the
        // game uses it: the input-content mode isn't free.
        if k.dynamic {
            let _: () = msg_send![&*d, setInputContentPropertiesEnabled: Bool::YES];
            let min_scale: f32 = msg_send![cls, supportedInputContentMinScaleForDevice: &*device.mtl];
            let max_scale: f32 = msg_send![cls, supportedInputContentMaxScaleForDevice: &*device.mtl];
            let want = k.out_w as f32 / k.in_w.max(1) as f32;
            let _: () = msg_send![&*d, setInputContentMinScale: want.max(min_scale).min(max_scale)];
            let _: () = msg_send![&*d, setInputContentMaxScale: (want * 3.0).max(min_scale).min(max_scale)];
        }
        let _: () = msg_send![&*d, setOutputResolutionMotionVectorsEnabled: Bool::new(k.flags & wire::M4DX_UPSCALE_MV_LOW_RES == 0)];
        let _: () = msg_send![&*d, setJitteredMotionVectorsEnabled: flag(wire::M4DX_UPSCALE_MV_JITTERED)];
    }
    let masked = k.mask != MTLPixelFormat::Invalid;
    if masked {
        unsafe {
            let _: () = msg_send![&*d, setReactiveMaskTextureEnabled: Bool::YES];
            let _: () = msg_send![&*d, setReactiveMaskTextureFormat: k.mask];
        }
    }
    let comp = compiler(device).ok_or("no MTL4Compiler")?;
    let obj: Option<Retained<AnyObject>> = unsafe { msg_send![&*d, newTemporalScalerWithDevice: &*device.mtl, compiler: &**comp] };
    let obj = obj.ok_or("MetalFX refused the scaler (formats or sizes)")?;
    LIVE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let obj = Arc::new(Obj(obj));
    let usage = unsafe {
        [
            msg_send![&*obj.0, colorTextureUsage],
            msg_send![&*obj.0, depthTextureUsage],
            msg_send![&*obj.0, motionTextureUsage],
            msg_send![&*obj.0, outputTextureUsage],
            if masked { msg_send![&*obj.0, reactiveMaskTextureUsage] } else { MTLTextureUsage::ShaderRead },
        ]
    };
    eprintln!(
        "m4dx: upscale: MetalFX temporal scaler {}x{} -> {}x{} (color {:?}, depth {:?}, motion {:?}, output {:?}, flags 0x{:x}{}{})",
        k.in_w, k.in_h, k.out_w, k.out_h, k.color, k.depth, k.motion, k.output, k.flags,
        if k.dynamic { ", dynamic input" } else { "" },
        if masked { ", mask" } else { "" }
    );
    Ok(Scaler { key: *k, obj, usage, scratch: [const { None }; 5] })
}

fn scratch_like(device: &Arc<Device>, t: &ProtocolObject<dyn MTLTexture>, usage: MTLTextureUsage) -> Option<Arc<Scratch>> {
    let td = MTLTextureDescriptor::new();
    td.setPixelFormat(t.pixelFormat());
    unsafe {
        td.setWidth(t.width());
        td.setHeight(t.height());
    }
    td.setStorageMode(MTLStorageMode::Private);
    td.setUsage(usage | MTLTextureUsage::ShaderRead);
    let s = device.mtl.newTextureWithDescriptor(&td)?;
    device.add_resident(ProtocolObject::from_ref(&*s));
    Some(Arc::new(Scratch(device.clone(), s)))
}

type Cenc = ProtocolObject<dyn MTL4ComputeCommandEncoder>;

/// The stages M4DX's own sync encoders around the scaler order: their copies (Blit) and, on the encoder's other side,
/// everything the queue runs. They are often without a copy, and barriers don't combine through a stage without work
/// (research/lost_waits.md). Before the scaler nothing depends on that: the caller's sync transfer names every stage. After
/// it, `Dispatch` covers only the scaler's compute encoders. MetalFX also opens a machine learning encoder (M2 Pro, macOS
/// 27.2.1; its last one is compute), and Apple doesn't say which one writes the output. M4DX_ECL_WIDE=1: every stage.
fn sync_stages() -> MTLStages {
    crate::queue::ecl_stages()
}

/// Opens a sync encoder: everything earlier in the queue before its copies.
pub fn open_sync(enc: &Cenc) {
    enc.barrierAfterQueueStages_beforeStages_visibilityOptions(MTLStages::All, sync_stages(), MTL4VisibilityOptions::Device);
}

/// Closes a sync encoder: its copies before everything later in the queue.
fn close_sync(enc: &Cenc) {
    enc.barrierAfterStages_beforeQueueStages_visibilityOptions(sync_stages(), MTLStages::All, MTL4VisibilityOptions::Device);
    enc.endEncoding();
}

fn tex(h: u64) -> Option<Arc<Texture>> {
    if h == 0 {
        None
    } else {
        unsafe { handles::texture(h) }
    }
}

/// Encodes the upscale into `cb`. `pre` is an open compute encoder (the caller's sync transfer and `open_sync` done);
/// this records the input copies into it and closes it in every case, so the scaler's own encoders, which carry no
/// barriers, run after all earlier work. After the scaler one more sync encoder (with the output copy, if any) orders
/// it before all later work: one full barrier on each side, however many copies.
pub fn encode(device: &Arc<Device>, cb: &ProtocolObject<dyn MTL4CommandBuffer>, c: &wire::m4dx_cmd_upscale, pre: &Cenc) -> Result<Option<InUse>, &'static str> {
    let mut pre_open = true;
    let r = encode_inner(device, cb, c, pre, &mut pre_open);
    if pre_open {
        close_sync(pre);
    }
    r
}

/// Whether the scaler for `new` takes changing input sizes: also at full size once the feature has used a smaller one. A
/// new scaler has no history, so without this the picture starts over each time a game's dynamic resolution reaches or
/// leaves full size.
fn stays_dynamic(old: Option<&Key>, new: &Key) -> bool {
    new.dynamic || old.is_some_and(|o| o.dynamic && *o == Key { dynamic: true, ..*new })
}

/// The scaler's input size. DLSS lets a game render larger than the size the feature was created with, up to the output's (Dynamic.Max in
/// nvngx's optimal settings; NVIDIA's DLSS guide, 3.2.2). The first such frame makes a scaler for the whole textures (at most the output's size),
/// not just this frame's size, or every step of a growing size would start the history over; it stays that large.
fn input_size(old: Option<(u32, u32)>, created: (u32, u32), content: (u32, u32), textures: (u32, u32), output: (u32, u32)) -> (u32, u32) {
    let one = |old: u32, created: u32, content: u32, texture: u32, output: u32| {
        let (content, old) = (content.min(texture), old.min(texture));
        if content <= created.max(old) { created.max(old) } else { texture.min(output).max(content) }
    };
    let old = old.unwrap_or(created);
    (one(old.0, created.0, content.0, textures.0, output.0), one(old.1, created.1, content.1, textures.1, output.1))
}

fn encode_inner(device: &Arc<Device>, cb: &ProtocolObject<dyn MTL4CommandBuffer>, c: &wire::m4dx_cmd_upscale, pre: &Cenc, pre_open: &mut bool) -> Result<Option<InUse>, &'static str> {
    let ((jx, jy), (mx, my), on) = *knobs();
    if !on {
        return Ok(None);
    }
    let color = tex(c.color).ok_or("no colour texture")?;
    let depth = tex(c.depth).ok_or("no depth texture")?;
    let motion = tex(c.motion).ok_or("no motion texture")?;
    let output = tex(c.output).ok_or("no output texture")?;
    let exposure = tex(c.exposure);
    let given_mask = tex(c.mask);
    let (in_w, in_h) = if c.in_w != 0 && c.in_h != 0 { (c.in_w, c.in_h) } else { (color.width, color.height) };
    let (out_w, out_h) = if c.out_w != 0 && c.out_h != 0 { (c.out_w, c.out_h) } else { (output.width, output.height) };
    let created = (in_w, in_h);
    let smallest = (color.width.min(depth.width), color.height.min(depth.height));
    // The last scaler's input size counts only while it is the same feature with the same output.
    let old = SCALERS.lock().unwrap().as_ref().and_then(|m| m.get(&c.feature)).map(|s| s.key).filter(|k| (k.out_w, k.out_h) == (out_w, out_h));
    let (in_w, in_h) = input_size(old.map(|k| (k.in_w, k.in_h)), created, (c.content_w, c.content_h), smallest, (out_w, out_h));
    let content_w = if c.content_w != 0 { c.content_w.min(in_w) } else { created.0 };
    let content_h = if c.content_h != 0 { c.content_h.min(in_h) } else { created.1 };
    let dynamic = match std::env::var("M4DX_FX_DYNAMIC").ok().as_deref().map(str::trim) {
        Some("1") => true,
        Some("0") => false,
        _ => content_w != in_w || content_h != in_h,
    };
    let forced = std::env::var("M4DX_FX_DYNAMIC").is_ok_and(|v| v.trim() == "0");
    // The output is a UAV write (NGX/FSR require the output in UNORDERED_ACCESS). An M4DX_RT_COMPRESS candidate: the
    // profile learns the UAV use, and a compressed one is written through its ShaderWrite twin, which is what the
    // transition out of UNORDERED_ACCESS copies back (queue.rs rtc_barrier). Writing the texture itself would be
    // overwritten by that copy. The twin is also copied into the texture right after the scaler, so the result is in
    // both whether or not the game leaves UNORDERED_ACCESS through a barrier (a texture created in that state may not).
    if let Some(r) = output.rtc.as_deref() {
        r.note_uav();
    }
    let twin = output.rtc.as_deref().and_then(|r| r.twin(device));
    let out_tex: &ProtocolObject<dyn MTLTexture> = twin.unwrap_or(&output.mtl);
    let mut key = Key {
        color: color.mtl.pixelFormat(),
        depth: depth.mtl.pixelFormat(),
        motion: motion.mtl.pixelFormat(),
        output: out_tex.pixelFormat(),
        in_w,
        in_h,
        out_w,
        out_h,
        flags: auto_exposure(c.flags & !wire::M4DX_UPSCALE_RESET),
        dynamic,
        mask: MTLPixelFormat::Invalid,
    };
    static REFUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let mut mask = given_mask.as_ref().filter(|m| mask_on() && !REFUSED.load(std::sync::atomic::Ordering::Relaxed) && mask_fits((m.width, m.height), (color.width, color.height), m.mtl.pixelFormat()));
    if let Some(m) = mask {
        key.mask = m.mtl.pixelFormat();
    }
    let mut g = SCALERS.lock().unwrap();
    let map = g.get_or_insert_with(HashMap::new);
    if !forced {
        key.dynamic = stays_dynamic(map.get(&c.feature).map(|s| &s.key), &key);
    }
    let dynamic = key.dynamic;
    let fresh = !map.get(&c.feature).is_some_and(|s| s.key == key);
    if fresh {
        let s = match make_scaler(device, &key) {
            Err(_) if mask.is_some() => {
                eprintln!("m4dx: upscale: MetalFX refused the mask (format {:?}): without it", key.mask);
                REFUSED.store(true, std::sync::atomic::Ordering::Relaxed);
                (mask, key.mask) = (None, MTLPixelFormat::Invalid);
                make_scaler(device, &key)
            }
            r => r,
        };
        map.insert(c.feature, s?);
    }
    let s = map.get_mut(&c.feature).unwrap();
    // Each texture as the scaler can take it: the game's own, or a scratch copy with the usage it needs.
    // Without a mask its place holds the colour texture and is never looked at (`n`).
    let n = 4 + mask.is_some() as usize;
    let games: [&ProtocolObject<dyn MTLTexture>; 5] = [&color.mtl, &depth.mtl, &motion.mtl, out_tex, mask.map_or(&*color.mtl, |m| &*m.mtl)];
    let owners: [&Arc<Texture>; 5] = [&color, &depth, &motion, &output, mask.unwrap_or(&color)];
    let mut used: [Option<Arc<Scratch>>; 5] = [const { None }; 5];
    for i in 0..n {
        let need = s.usage[i];
        if games[i].usage().contains(need) {
            continue;
        }
        // M4DX_RT_COMPRESS dropped ShaderWrite (the scaler writes the output, may read inputs as storage): record it as a
        // UAV use, so the next session creates the texture with ShaderWrite and this per-frame copy goes away.
        if need.contains(MTLTextureUsage::ShaderWrite) {
            if let Some(r) = owners[i].rtc.as_deref() {
                r.note_uav();
            }
        }
        if s.scratch[i].as_ref().is_none_or(|t| t.1.width() != games[i].width() || t.1.height() != games[i].height()) {
            s.scratch[i] = scratch_like(device, games[i], need);
            if s.scratch[i].is_some() {
                eprintln!("m4dx: upscale: texture {i} lacks usage {:?} (has {:?}): through a scratch copy", need, games[i].usage());
            }
        }
        used[i] = s.scratch[i].clone();
    }
    for i in [0, 1, 2, 4] {
        if let Some(t) = &used[i] {
            unsafe { pre.copyFromTexture_toTexture(games[i], &t.1) };
        }
    }
    close_sync(pre);
    *pre_open = false;
    let pick = |i: usize| -> &ProtocolObject<dyn MTLTexture> { used[i].as_ref().map_or(games[i], |t| &*t.1) };
    let o = &*s.obj.0;
    unsafe {
        let _: () = msg_send![o, setColorTexture: pick(0)];
        let _: () = msg_send![o, setDepthTexture: pick(1)];
        let _: () = msg_send![o, setMotionTexture: pick(2)];
        let _: () = msg_send![o, setOutputTexture: pick(3)];
        let ex: Option<&ProtocolObject<dyn MTLTexture>> = exposure.as_deref().map(|t| &*t.mtl);
        let _: () = msg_send![o, setExposureTexture: ex];
        if mask.is_some() {
            let _: () = msg_send![o, setReactiveMaskTexture: pick(4)];
        }
        let _: () = msg_send![o, setPreExposure: c.pre_exposure];
        let _: () = msg_send![o, setJitterOffsetX: c.jitter_x * jx];
        let _: () = msg_send![o, setJitterOffsetY: c.jitter_y * jy];
        let _: () = msg_send![o, setMotionVectorScaleX: c.mv_scale_x * mx];
        let _: () = msg_send![o, setMotionVectorScaleY: c.mv_scale_y * my];
        let _: () = msg_send![o, setReset: Bool::new(fresh || c.flags & wire::M4DX_UPSCALE_RESET != 0)];
        let _: () = msg_send![o, setDepthReversed: Bool::new(c.flags & wire::M4DX_UPSCALE_DEPTH_REVERSED != 0)];
        if dynamic {
            let _: () = msg_send![o, setInputContentWidth: content_w as usize];
            let _: () = msg_send![o, setInputContentHeight: content_h as usize];
        }
        let _: () = msg_send![o, encodeToCommandBuffer: cb];
    }
    // After the scaler: its writes before all later work (and the output copy, if the output went through scratch).
    crate::stats::enc_open(cb as *const _ as *const u8 as usize, "fx_post");
    let post = cb.computeCommandEncoder().ok_or("no encoder after the scaler")?;
    open_sync(&post);
    let mut seen: Vec<(&str, &ProtocolObject<dyn MTLTexture>)> = vec![("color", games[0]), ("depth", games[1]), ("motion", games[2]), ("output", pick(3))];
    if let Some(m) = &given_mask {
        seen.push(("mask", &m.mtl));
    }
    crate::fx_dump::frame(device, &post, c, fresh || c.flags & wire::M4DX_UPSCALE_RESET != 0, &seen);
    if let Some(t) = &used[3] {
        unsafe { post.copyFromTexture_toTexture(&t.1, games[3]) };
    }
    if twin.is_some() {
        // games[3] is the twin here; a copy above wrote it first (copies in one encoder may overlap: a barrier).
        if used[3].is_some() {
            post.barrierAfterEncoderStages_beforeEncoderStages_visibilityOptions(MTLStages::Blit, MTLStages::Blit, MTL4VisibilityOptions::Device);
        }
        unsafe { post.copyFromTexture_toTexture(games[3], &output.mtl) };
    }
    close_sync(&post);
    crate::stats::count(crate::stats::UPSCALES, 1);
    drop(seen);
    let used = InUse(s.obj.clone(), used);
    // A list submitted before the release and encoded after it.
    if RELEASED.lock().unwrap().contains(&c.feature) {
        map.remove(&c.feature);
    }
    Ok(Some(used))
}

#[cfg(test)]
mod dynamic_tests {
    use super::*;

    #[test]
    fn full_size_keeps_a_dynamic_scaler() {
        let f = MTLPixelFormat::RGBA16Float;
        let k = |in_w, dynamic| Key { color: f, depth: f, motion: f, output: f, in_w, in_h: 720, out_w: 2560, out_h: 1440, flags: 0, dynamic, mask: MTLPixelFormat::Invalid };
        // Never smaller than full size: the cheaper kind. From the first smaller frame on: the one that takes both.
        assert!(!stays_dynamic(None, &k(1280, false)) && !stays_dynamic(Some(&k(1280, false)), &k(1280, false)));
        assert!(stays_dynamic(Some(&k(1280, false)), &k(1280, true)));
        assert!(stays_dynamic(Some(&k(1280, true)), &k(1280, false)));
        // Another quality mode is another scaler anyway: it starts with the cheaper kind.
        assert!(!stays_dynamic(Some(&k(1280, true)), &k(1706, false)));
    }

    #[test]
    fn a_render_size_above_the_first_one() {
        let (made, out) = ((1280, 720), (1920, 1080));
        let size = |old, content, textures| input_size(old, made, content, textures, out);
        // At or below the size at creation (or none given): that size, whatever the textures have to spare.
        assert_eq!(size(None, (1280, 720), made), made);
        assert_eq!(size(None, (0, 0), out), made);
        assert_eq!(size(None, (1000, 600), out), made);
        // Above it: at once the textures' size, and it stays; never less than the frame, never more than the textures.
        assert_eq!(size(None, (1400, 788), out), out);
        assert_eq!(size(Some(out), (1000, 600), out), out);
        assert_eq!(size(None, (1400, 788), (1500, 800)), (1500, 800));
        assert_eq!(size(None, (1400, 788), made), made);
        assert_eq!(size(None, (1400, 788), (2560, 1440)), out);
    }

    #[test]
    fn only_a_mask_of_the_input_size_is_used() {
        let ok = |m, f| mask_fits(m, (1280, 800), f);
        assert!(ok((1280, 800), MTLPixelFormat::R8Unorm) && ok((1280, 800), MTLPixelFormat::R16Float));
        assert!(!ok((640, 400), MTLPixelFormat::R8Unorm) && !ok((1920, 1200), MTLPixelFormat::R8Unorm));
        assert!(!ok((1280, 800), MTLPixelFormat::R8Uint) && !ok((1280, 800), MTLPixelFormat::Depth32Float));
    }
}
