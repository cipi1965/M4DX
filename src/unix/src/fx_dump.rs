// SPDX-License-Identifier: LGPL-3.0-or-later
//! `M4DX_FX_DUMP=<folder>`: records what the temporal scaler (upscale.rs) got and made, to run it again offline (bench/fxreplay.m) with other
//! settings. Starts when the file `<folder>/go` appears; the number in it is how many frames (default 60, at most 240).
//! One file per frame, `fNNNN.bin`: 4096 bytes of `key value...` lines, then the textures' rows without padding, at the offsets
//! given in the header. About 27 MB a frame at 1280x800 -> 1920x1200. The files hold the game's pictures: don't share them.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::*;

use crate::device::Device;
use crate::wire;

type Tex = ProtocolObject<dyn MTLTexture>;

const HEAD: usize = 4096;
/// A frame's buffer is read this many scaler calls later: far more than the frames a swapchain lets a game run ahead.
const LATER: usize = 12;

struct Frame {
    n: usize,
    head: String,
    buf: Retained<ProtocolObject<dyn MTLBuffer>>,
    len: usize,
    age: usize,
}
unsafe impl Send for Frame {}

struct Dump {
    dir: PathBuf,
    left: Option<usize>,
    n: usize,
    held: Vec<Frame>,
}

fn state() -> Option<&'static Mutex<Dump>> {
    static S: OnceLock<Option<Mutex<Dump>>> = OnceLock::new();
    S.get_or_init(|| {
        let dir = std::env::var("M4DX_FX_DUMP").ok().filter(|d| !d.is_empty() && d != "0")?;
        Some(Mutex::new(Dump { dir: dir.into(), left: None, n: 0, held: Vec::new() }))
    })
    .as_ref()
}

/// Bytes per texel of the plane that is copied (depth for depth-stencil formats).
fn texel(f: MTLPixelFormat) -> Option<usize> {
    Some(match f {
        MTLPixelFormat::R8Unorm => 1,
        MTLPixelFormat::R16Float | MTLPixelFormat::R16Unorm | MTLPixelFormat::RG8Unorm | MTLPixelFormat::Depth16Unorm => 2,
        MTLPixelFormat::RGBA16Float => 8,
        MTLPixelFormat::RGB10A2Unorm | MTLPixelFormat::BGR10A2Unorm | MTLPixelFormat::RG11B10Float | MTLPixelFormat::RGBA8Unorm | MTLPixelFormat::RGBA8Unorm_sRGB
        | MTLPixelFormat::BGRA8Unorm | MTLPixelFormat::RG16Float | MTLPixelFormat::R32Float | MTLPixelFormat::Depth32Float | MTLPixelFormat::Depth32Float_Stencil8 => 4,
        _ => return None,
    })
}

fn frames_wanted(go: &Path) -> Option<usize> {
    let s = std::fs::read_to_string(go).ok()?;
    Some(s.trim().parse().unwrap_or(60).min(240))
}

fn write(dir: &Path, f: &Frame) -> std::io::Result<()> {
    let mut head = f.head.clone().into_bytes();
    head.resize(HEAD, b'\n');
    let bytes = unsafe { std::slice::from_raw_parts(f.buf.contents().as_ptr() as *const u8, f.len) };
    let mut o = std::fs::File::create(dir.join(format!("f{:04}.bin", f.n)))?;
    o.write_all(&head)?;
    o.write_all(bytes)
}

/// Called once per scaler call, with the encoder after it (its barrier against the scaler is done).
pub fn frame(device: &Arc<Device>, enc: &ProtocolObject<dyn MTL4ComputeCommandEncoder>, c: &wire::m4dx_cmd_upscale, reset: bool, textures: &[(&str, &Tex)]) {
    let Some(s) = state() else { return };
    let mut s = s.lock().unwrap_or_else(|e| e.into_inner());
    let s = &mut *s;
    s.held.iter_mut().for_each(|f| f.age += 1);
    while s.held.first().is_some_and(|f| f.age >= LATER) {
        let f = s.held.remove(0);
        if let Err(e) = write(&s.dir, &f) {
            eprintln!("m4dx: fx dump: {e}");
            s.left = Some(0);
        }
        device.remove_resident(ProtocolObject::from_ref(&*f.buf));
        if s.left == Some(0) && s.held.is_empty() {
            eprintln!("m4dx: fx dump: finished, {} frames in {}", s.n, s.dir.display());
        }
    }
    if s.left.is_none() {
        s.left = frames_wanted(&s.dir.join("go"));
    }
    let Some(left) = s.left.filter(|l| *l > 0) else { return };
    let mut head = format!(
        "fxdump 1\nsize {} {} {} {} content {} {}\njitter {} {}\nmvscale {} {}\npreexposure {}\nflags {} reset {}\n",
        c.in_w, c.in_h, c.out_w, c.out_h, c.content_w, c.content_h, c.jitter_x, c.jitter_y, c.mv_scale_x, c.mv_scale_y, c.pre_exposure, c.flags, reset as u32
    );
    let mut plan = Vec::new();
    let mut len = 0usize;
    for (name, t) in textures {
        let f = t.pixelFormat();
        let Some(b) = texel(f) else {
            head += &format!("skipped {name} format {}\n", f.0);
            continue;
        };
        let (w, h) = (t.width(), t.height());
        head += &format!("texture {name} format {} {w} {h} texel {b} offset {}\n", f.0, HEAD + len);
        plan.push((*t, len, w, h, b));
        len = (len + w * h * b).next_multiple_of(256);
    }
    let Some(buf) = device.mtl.newBufferWithLength_options(len.max(16), MTLResourceOptions::StorageModeShared) else { return };
    device.add_resident(ProtocolObject::from_ref(&*buf));
    for (t, at, w, h, b) in plan {
        let stencil = t.pixelFormat() == MTLPixelFormat::Depth32Float_Stencil8;
        let opt = if stencil { MTLBlitOption::DepthFromDepthStencil } else { MTLBlitOption::None };
        unsafe {
            enc.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage_options(
                t, 0, 0, MTLOrigin { x: 0, y: 0, z: 0 }, MTLSize { width: w, height: h, depth: 1 }, &buf, at, w * b, w * b * h, opt,
            )
        };
    }
    s.held.push(Frame { n: s.n, head, buf, len, age: 0 });
    s.n += 1;
    s.left = Some(left - 1);
}
