// SPDX-License-Identifier: LGPL-3.0-or-later
//! M4DX_OP_UPSCALE: DLSS Super Resolution calls (recorded by M4DX's nvngx.dll, src/nvngx) run on Metal's temporal scaler
//! (MetalFX, MTL4FXTemporalScaler) in the command buffer being encoded.
//!
//! One scaler per NGX feature instance (its temporal history), rebuilt when the formats or sizes change. Textures whose
//! usage the scaler can't take go through a scratch texture with the right usage: inputs copied in before, the output
//! copied out after. MetalFX asks for ShaderRead on the inputs and ShaderRead|ShaderWrite|RenderTarget on the output
//! (M5 Max, macOS 27.2.1; bench/fxoutbench.m prints it), so the output is copied when the game created it:
//! - with ALLOW_UNORDERED_ACCESS but not ALLOW_RENDER_TARGET (all DLSS asks for): no RenderTarget, every frame of every
//!   launch. `M4DX_FX_OUTPUT_RT=1` creates such textures with RenderTarget (`output_shape`), and the copy goes away.
//! - with both, and M4DX_RT_COMPRESS compressed it (a launch before this one saw it, but never as a UAV): through the
//!   ShaderWrite twin, this launch only; the profile then knows the UAV use.
//! - without ALLOW_UNORDERED_ACCESS (not valid for DLSS): no ShaderWrite, every frame.
//!
//! Conventions that differ between DLSS and MetalFX are knobs until settled on real frames:
//! `M4DX_FX_JITTER=<sx>,<sy>` and `M4DX_FX_MV=<sx>,<sy>` multiply the jitter and the motion-vector scale (default 1,1).
//! `M4DX_FX=0` skips the upscale (the output keeps what it had: a diagnostic).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, ProtocolObject};
use objc2_metal::*;

use crate::device::{Device, TexShape, Texture};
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
}

struct Scaler {
    key: Key,
    obj: Retained<AnyObject>,
    usage: [MTLTextureUsage; 4], // color, depth, motion, output
    scratch: [Option<Retained<ProtocolObject<dyn MTLTexture>>>; 4],
}
unsafe impl Send for Scaler {}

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

/// `M4DX_FX_OUTPUT_RT=1`: textures that may be a DLSS output (`output_shape`) also get RenderTarget usage. Default off.
/// Read once: a texture's heap size and its creation must agree.
pub fn output_rt() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_FX_OUTPUT_RT").is_ok_and(|v| v.trim() == "1"))
}

/// Whether a texture of this shape, created as `fmt`, could be a DLSS output that lacks only RenderTarget: a plain 2D
/// UAV texture in a colour format games upscale to. By shape, because the game creates it before M4DX can know its use.
/// These textures have ShaderWrite and PixelFormatView, so they are uncompressed on Apple8 and Apple9 already.
pub fn output_shape(s: &TexShape, fmt: MTLPixelFormat) -> bool {
    use MTLPixelFormat as F;
    let deny = wire::M4DX_TEXTURE_RENDER_TARGET | wire::M4DX_TEXTURE_DEPTH_STENCIL | wire::M4DX_TEXTURE_CPU_ACCESS;
    s.flags & wire::M4DX_TEXTURE_UNORDERED != 0
        && s.flags & deny == 0
        && s.dimension == 3
        && s.depth_or_array <= 1
        && s.mips <= 1
        && s.samples <= 1
        && matches!(fmt, F::RGBA16Float | F::RGBA32Float | F::RG11B10Float | F::RGB10A2Unorm | F::RGBA8Unorm | F::BGRA8Unorm)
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
    let comp = compiler(device).ok_or("no MTL4Compiler")?;
    let obj: Option<Retained<AnyObject>> = unsafe { msg_send![&*d, newTemporalScalerWithDevice: &*device.mtl, compiler: &**comp] };
    let obj = obj.ok_or("MetalFX refused the scaler (formats or sizes)")?;
    let usage = unsafe {
        [
            msg_send![&*obj, colorTextureUsage],
            msg_send![&*obj, depthTextureUsage],
            msg_send![&*obj, motionTextureUsage],
            msg_send![&*obj, outputTextureUsage],
        ]
    };
    eprintln!(
        "m4dx: upscale: MetalFX temporal scaler {}x{} -> {}x{} (color {:?}, depth {:?}, motion {:?}, output {:?}, flags 0x{:x}{})",
        k.in_w, k.in_h, k.out_w, k.out_h, k.color, k.depth, k.motion, k.output, k.flags,
        if k.dynamic { ", dynamic input" } else { "" }
    );
    Ok(Scaler { key: *k, obj, usage, scratch: [None, None, None, None] })
}

fn scratch_like(device: &Device, t: &ProtocolObject<dyn MTLTexture>, usage: MTLTextureUsage) -> Option<Retained<ProtocolObject<dyn MTLTexture>>> {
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
    Some(s)
}

type Cenc = ProtocolObject<dyn MTL4ComputeCommandEncoder>;

/// The stages M4DX's own sync encoders around the scaler order: their copies (Blit) and, on the encoder's other side,
/// everything the queue runs.
fn sync_stages() -> MTLStages {
    MTLStages::Dispatch | MTLStages::Blit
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
pub fn encode(device: &Arc<Device>, cb: &ProtocolObject<dyn MTL4CommandBuffer>, c: &wire::m4dx_cmd_upscale, pre: &Cenc) -> Result<(), &'static str> {
    let mut pre_open = true;
    let r = encode_inner(device, cb, c, pre, &mut pre_open);
    if pre_open {
        close_sync(pre);
    }
    r
}

fn encode_inner(device: &Arc<Device>, cb: &ProtocolObject<dyn MTL4CommandBuffer>, c: &wire::m4dx_cmd_upscale, pre: &Cenc, pre_open: &mut bool) -> Result<(), &'static str> {
    let ((jx, jy), (mx, my), on) = *knobs();
    if !on {
        return Ok(());
    }
    let color = tex(c.color).ok_or("no colour texture")?;
    let depth = tex(c.depth).ok_or("no depth texture")?;
    let motion = tex(c.motion).ok_or("no motion texture")?;
    let output = tex(c.output).ok_or("no output texture")?;
    let exposure = tex(c.exposure);
    let (in_w, in_h) = if c.in_w != 0 && c.in_h != 0 { (c.in_w, c.in_h) } else { (color.width, color.height) };
    let (out_w, out_h) = if c.out_w != 0 && c.out_h != 0 { (c.out_w, c.out_h) } else { (output.width, output.height) };
    let content_w = if c.content_w != 0 { c.content_w.min(in_w) } else { in_w };
    let content_h = if c.content_h != 0 { c.content_h.min(in_h) } else { in_h };
    let dynamic = match std::env::var("M4DX_FX_DYNAMIC").ok().as_deref().map(str::trim) {
        Some("1") => true,
        Some("0") => false,
        _ => content_w != in_w || content_h != in_h,
    };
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
    let key = Key {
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
    };
    let mut g = SCALERS.lock().unwrap();
    let map = g.get_or_insert_with(HashMap::new);
    let fresh = !map.get(&c.feature).is_some_and(|s| s.key == key);
    if fresh {
        map.insert(c.feature, make_scaler(device, &key)?);
    }
    let s = map.get_mut(&c.feature).unwrap();
    // Each texture as the scaler can take it: the game's own, or a scratch copy with the usage it needs.
    let games: [&ProtocolObject<dyn MTLTexture>; 4] = [&color.mtl, &depth.mtl, &motion.mtl, out_tex];
    let owners: [&Arc<Texture>; 4] = [&color, &depth, &motion, &output];
    let mut used: [Option<Retained<ProtocolObject<dyn MTLTexture>>>; 4] = [None, None, None, None];
    for i in 0..4 {
        let need = s.usage[i];
        if games[i].usage().contains(need) {
            continue;
        }
        // If M4DX_RT_COMPRESS dropped ShaderWrite (the scaler writes the output, may read inputs as storage): record it as
        // a UAV use, so the next session creates the texture with ShaderWrite and this per-frame copy goes away.
        if need.contains(MTLTextureUsage::ShaderWrite) {
            if let Some(r) = owners[i].rtc.as_deref() {
                r.note_uav();
            }
        }
        if s.scratch[i].as_ref().is_none_or(|t| t.width() != games[i].width() || t.height() != games[i].height()) {
            s.scratch[i] = scratch_like(device, games[i], need);
            if s.scratch[i].is_some() {
                eprintln!("m4dx: upscale: texture {i} lacks usage {:?} (has {:?}): through a scratch copy", need, games[i].usage());
            }
        }
        used[i] = s.scratch[i].clone();
    }
    for i in 0..3 {
        if let Some(t) = &used[i] {
            unsafe { pre.copyFromTexture_toTexture(games[i], t) };
        }
    }
    close_sync(pre);
    *pre_open = false;
    let pick = |i: usize| -> &ProtocolObject<dyn MTLTexture> { used[i].as_deref().unwrap_or(games[i]) };
    let o = &*s.obj;
    unsafe {
        let _: () = msg_send![o, setColorTexture: pick(0)];
        let _: () = msg_send![o, setDepthTexture: pick(1)];
        let _: () = msg_send![o, setMotionTexture: pick(2)];
        let _: () = msg_send![o, setOutputTexture: pick(3)];
        let ex: Option<&ProtocolObject<dyn MTLTexture>> = exposure.as_deref().map(|t| &*t.mtl);
        let _: () = msg_send![o, setExposureTexture: ex];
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
    if let Some(t) = &used[3] {
        unsafe { post.copyFromTexture_toTexture(t, games[3]) };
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
    let copies = used.iter().flatten().count() + twin.is_some() as usize;
    if copies != 0 {
        crate::stats::count(crate::stats::UPSCALE_COPIES, copies as u64);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{M4DX_TEXTURE_CPU_ACCESS as CPU, M4DX_TEXTURE_RENDER_TARGET as RT, M4DX_TEXTURE_UNORDERED as UAV};

    // R16G16B16A16_FLOAT, R10G10B10A2_UNORM, R11G11B10_FLOAT and the TYPELESS formats of R16G16B16A16, R10G10B10A2, R8G8B8A8.
    const FORMATS: [u32; 6] = [10, 24, 26, 9, 23, 27];

    fn usage(dxgi: u32, flags: u32, compress: bool) -> MTLTextureUsage {
        TexShape::simple_2d(1814, 1178, dxgi, flags).descriptor_with(compress).unwrap().0.usage()
    }

    #[test]
    fn output_usage_by_creation_flags() {
        for f in FORMATS {
            // Both flags: what MetalFX asks for, whatever the format.
            assert!(usage(f, RT | UAV, false).contains(MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite | MTLTextureUsage::RenderTarget));
            // Compressed by M4DX_RT_COMPRESS, and created without UAV: no ShaderWrite.
            assert!(!usage(f, RT | UAV, true).contains(MTLTextureUsage::ShaderWrite));
            assert!(!usage(f, RT, false).contains(MTLTextureUsage::ShaderWrite));
            // UAV only: RenderTarget only with M4DX_FX_OUTPUT_RT=1.
            let u = usage(f, UAV, false);
            assert!(u.contains(MTLTextureUsage::ShaderWrite));
            assert_eq!(u.contains(MTLTextureUsage::RenderTarget), output_rt());
        }
    }

    #[test]
    fn output_shapes() {
        let ok = |s: &TexShape| crate::formats::texture_format(s.dxgi_format, false).is_some_and(|f| output_shape(s, f));
        let s = TexShape::simple_2d(1814, 1178, 10, UAV);
        for f in FORMATS {
            assert!(ok(&TexShape { dxgi_format: f, ..s }));
        }
        // Already a target, not a UAV, CPU-visible; R32_UINT; mips, arrays, 3D.
        for flags in [RT | UAV, 0, RT, UAV | CPU] {
            assert!(!ok(&TexShape { flags, ..s }));
        }
        assert!(!ok(&TexShape { dxgi_format: 42, ..s }));
        assert!(!ok(&TexShape { mips: 2, ..s }));
        assert!(!ok(&TexShape { depth_or_array: 6, ..s }));
        assert!(!ok(&TexShape { dimension: 4, ..s }));
    }
}
