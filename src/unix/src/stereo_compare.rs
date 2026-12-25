// SPDX-License-Identifier: LGPL-3.0-or-later
//! `M4DX_STEREO=sbs M4DX_STEREO_COMPARE=<n>`: pixel-exact ground truth for `reproject` (research/stereo.md, "Haze
//! metric"). sbs renders the right eye for real; on the n-th present (counted here) the present command buffer also
//! runs reproject's compose of the left eye, with this frame's UI cut, into an offscreen texture two eyes wide. The
//! left eye (the game's back buffer), the sbs right eye (its twin) and that compose are copied into shared buffers and,
//! once the GPU is done, written as `<M4DX_STEREO_COMPARE_PATH>-<n>-{left,sbs,reproject}.png` (default prefix
//! /tmp/m4dx-stereo-compare). The right half of `reproject` and `sbs` are then the same view made two ways: their
//! difference is reproject's error (haze, smear, holes), and tools/stereo/haze.py scores it.
//!
//! `M4DX_STEREO_COMPARE_COUNT=<k>` (default 1) dumps k presents from the n-th on, every `M4DX_STEREO_COMPARE_EVERY`
//! (default 1): a sequence for temporal work (background history). Each dumped present also writes this eye's envelope
//! map as raw RG16Float `<prefix>-<present>-env.f16` (eye size). A single dump blocks the present until written. A
//! sequence stays in memory (~70 MB per present at 1920x1200 per eye) and a thread writes it after its last present, once
//! the GPU is done: writing takes ~200 ms per present, and a game slowed to 5 fps moves 200 ms' worth between two of its
//! frames. `<prefix>-times.txt` then lists the ms between dumped presents. `M4DX_STEREO_COMPARE_MAX_MB` (default 4096) limits
//! the memory: the sequence ends early there and is written. So it is when the game releases the swapchain, which waits for
//! the files. A process that is killed, or exits without that, loses what isn't written yet: wait for "sequence written".
//! `M4DX_STEREO_COMPARE_TRIGGER=<file>`: the sequence starts at the first present (n-th or later) at which that file
//! exists, so a test driver can start it at a phase of its own (a camera move) whatever the load time.
//!
//! Unset (or any mode but sbs): `frame()` is one cached check per present, and the UI cut stays off in sbs.
//! Set: the cut runs in sbs too (it needs every frame, to plan the snapshots of the next), as in reproject.
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use objc2::runtime::ProtocolObject;
use objc2_metal::*;

use crate::device::{Buffer, Device, Mtl, Texture};

/// The present to compare (1-based, counted by `encode`), or None. Only with M4DX_STEREO=sbs.
pub fn frame() -> Option<u64> {
    static F: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *F.get_or_init(|| {
        let n = std::env::var("M4DX_STEREO_COMPARE").ok().and_then(|v| v.trim().parse::<u64>().ok()).filter(|&n| n > 0)?;
        if crate::stereo::mode() != crate::stereo::Mode::Sbs {
            eprintln!("m4dx: stereo compare: M4DX_STEREO_COMPARE needs M4DX_STEREO=sbs, ignored");
            return None;
        }
        Some(n)
    })
}

/// (count, every) of the dumped sequence: M4DX_STEREO_COMPARE_COUNT (1), M4DX_STEREO_COMPARE_EVERY (1).
fn seq() -> (u64, u64) {
    static S: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    *S.get_or_init(|| {
        let g = |k: &str| std::env::var(k).ok().and_then(|v| v.trim().parse::<u64>().ok()).filter(|&v| v > 0).unwrap_or(1);
        (g("M4DX_STEREO_COMPARE_COUNT"), g("M4DX_STEREO_COMPARE_EVERY"))
    })
}

fn trigger() -> Option<&'static PathBuf> {
    static T: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    T.get_or_init(|| std::env::var("M4DX_STEREO_COMPARE_TRIGGER").ok().filter(|v| !v.trim().is_empty()).map(PathBuf::from)).as_ref()
}

struct State {
    presents: u64,
    start: Option<u64>,
    reproject: Option<crate::stereo_reproject::Reproject>,
}
/// A sequence's dumps, until it is over.
struct Held<T> {
    items: Vec<T>,
    bytes: u64,
    /// Over: nothing more is recorded.
    closed: bool,
}

impl<T> Held<T> {
    const fn new() -> Self {
        Held { items: Vec::new(), bytes: 0, closed: false }
    }

    /// Keeps a dump of `bytes`; whether one more like it still fits into `max` bytes.
    fn push(&mut self, item: T, bytes: u64, max: u64) -> bool {
        self.items.push(item);
        self.bytes += bytes;
        self.bytes + bytes <= max
    }

    /// Ends the sequence: its dumps, if there are any. Before the first one there is nothing to end (a game may release a
    /// swapchain long before the sequence starts).
    fn close(&mut self) -> Option<Vec<T>> {
        if self.items.is_empty() {
            return None;
        }
        self.closed = true;
        self.bytes = 0;
        Some(std::mem::take(&mut self.items))
    }
}

/// A dump, when it was presented, and the timeline and its value once the GPU is past it.
type Dump = (Pending, std::time::Instant, Arc<crate::gpuevent::Timeline>, u64);
static HELD: Mutex<Held<Dump>> = Mutex::new(Held::new());
static WRITER: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

/// M4DX_STEREO_COMPARE_MAX_MB (4096), in bytes.
fn max_bytes() -> u64 {
    let mb = std::env::var("M4DX_STEREO_COMPARE_MAX_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).filter(|&v| v > 0).unwrap_or(4096);
    mb.saturating_mul(1 << 20)
}

/// The sequence is over: a thread writes what it holds.
fn end_sequence() {
    let Some(held) = HELD.lock().unwrap().close() else { return };
    *WRITER.lock().unwrap() = Some(std::thread::spawn(move || write_held(held)));
}

/// The swapchain goes: writes a sequence that isn't over yet and waits for the writer.
pub fn flush() {
    if frame().is_none() {
        return;
    }
    end_sequence();
    let w = WRITER.lock().unwrap().take();
    if let Some(w) = w {
        let _ = w.join();
    }
}

static STATE: Mutex<State> = Mutex::new(State { presents: 0, start: None, reproject: None });

/// What the compare frame's command buffer copies out, read back by `finish` once the GPU is past it.
pub struct Pending {
    n: u64,
    out: Vec<(String, Buffer, u32, u32, MTLPixelFormat)>,
    /// The sequence's last present.
    last: bool,
    /// The compose's target, resident until `write`.
    off: Mtl<ProtocolObject<dyn MTLTexture>>,
    _keep: Vec<Mtl<ProtocolObject<dyn MTLTexture>>>,
}
unsafe impl Send for Pending {}

fn bytes_per_pixel(f: MTLPixelFormat) -> Option<u32> {
    match f {
        MTLPixelFormat::RGBA8Unorm | MTLPixelFormat::RGBA8Unorm_sRGB | MTLPixelFormat::BGRA8Unorm | MTLPixelFormat::BGRA8Unorm_sRGB | MTLPixelFormat::RGB10A2Unorm | MTLPixelFormat::BGR10A2Unorm => Some(4),
        MTLPixelFormat::RGBA16Float => Some(8),
        MTLPixelFormat::RG16Float | MTLPixelFormat::RG11B10Float | MTLPixelFormat::RG16Unorm | MTLPixelFormat::Depth32Float | MTLPixelFormat::Depth32Float_Stencil8 => Some(4),
        _ => None,
    }
}

/// Every present while comparing (sbs, after the present pass, same command buffer). Runs the UI cut; on the n-th
/// present also encodes the compose and the copies, and returns what `finish` must read back after the commit.
#[cold]
pub fn encode(device: &Arc<Device>, cb: &ProtocolObject<dyn MTL4CommandBuffer>, back: &Texture, dfmt: MTLPixelFormat, bufs: &[Arc<Texture>]) -> Option<Pending> {
    let n = frame()?;
    let cut = crate::stereo_cut::end_frame(bufs);
    let mut st = STATE.lock().unwrap();
    st.presents += 1;
    let (count, every) = seq();
    if st.presents < n {
        return None;
    }
    let base = match trigger() {
        None => n,
        Some(t) => {
            if st.start.is_none() && t.exists() {
                eprintln!("m4dx: stereo compare: trigger {} at present {}", t.display(), st.presents);
                st.start = Some(st.presents);
            }
            st.start?
        }
    };
    let k = st.presents - base;
    if k / every >= count {
        // The last present may have been skipped below: end the sequence here too.
        if count > 1 && k == count * every {
            end_sequence();
        }
        return None;
    }
    if k % every != 0 || HELD.lock().unwrap().closed {
        return None;
    }
    let n = st.presents;
    let twin = crate::stereo_sbs::twin_of(back);
    let Some(twin) = twin else {
        eprintln!("m4dx: stereo compare: present {n} has no right-eye twin yet (try a later present)");
        return None;
    };
    if cut.is_none() {
        eprintln!("m4dx: stereo compare: present {n} has no UI cut (no depth/scene snapshot): the compose warps the whole frame");
    }
    // The cut's scene snapshot, dumped too (what the compose treats as "the frame without UI").
    // The depth snapshot as raw f32 (depth plane): offline work on the disparity (tools/stereo).
    let depth = cut.as_ref().and_then(|c| c.depth_snap.as_ref().map(|t| crate::device::Mtl(t.0.clone())));
    let scene = cut.as_ref().and_then(|c| {
        eprintln!("m4dx: stereo compare: present {n} cut kind {} scene_snap {} depth_snap {}", c.roles.kind(), c.scene_snap.is_some(), c.depth_snap.is_some());
        c.scene_snap.as_ref().map(|t| crate::device::Mtl(t.0.clone()))
    });
    if st.reproject.as_ref().is_none_or(|r| r.format() != dfmt) {
        match crate::stereo_reproject::Reproject::new(device, dfmt) {
            Ok(r) => st.reproject = Some(r),
            Err(e) => {
                eprintln!("m4dx: stereo compare: reproject unavailable: {e}");
                return None;
            }
        }
    }
    let (w, h) = (back.width, back.height);
    let d = MTLTextureDescriptor::new();
    d.setTextureType(MTLTextureType::Type2D);
    d.setPixelFormat(dfmt);
    unsafe {
        d.setWidth((w * 2) as usize);
        d.setHeight(h as usize);
    }
    d.setStorageMode(MTLStorageMode::Private);
    d.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
    let off = device.mtl.newTextureWithDescriptor(&d)?;
    device.add_resident(ProtocolObject::from_ref(&*off));
    if let Err(e) = st.reproject.as_mut().unwrap().encode(cb, &off, back, cut, None) {
        eprintln!("m4dx: stereo compare: compose failed: {e}");
        return None;
    }
    let env = st.reproject.as_ref().unwrap().env_map();
    drop(st);

    let mut srcs: Vec<(String, &ProtocolObject<dyn MTLTexture>, u32)> = vec![("left".into(), &back.mtl, w), ("sbs".into(), &twin.mtl, w), ("reproject".into(), &off, w * 2)];
    // M4DX_STEREO_COMPARE_TWINS=1: every eye-sized game texture and its right-eye twin, as they are at present.
    let pairs = if std::env::var_os("M4DX_STEREO_COMPARE_TWINS").is_some() { crate::stereo_sbs::twin_pairs() } else { Vec::new() };
    for (i, (o, t)) in pairs.iter().enumerate() {
        if o.mtl.textureType() != MTLTextureType::Type2D || o.mtl.sampleCount() != 1 {
            continue;
        }
        srcs.push((format!("t{i:02}-f{}-{}x{}-L", o.dxgi_format, o.width, o.height), &o.mtl, o.width));
        srcs.push((format!("t{i:02}-f{}-{}x{}-R", o.dxgi_format, o.width, o.height), &t.mtl, o.width));
    }
    if let Some(e) = env.as_ref() {
        srcs.push(("env".into(), e, w));
    }
    if let Some(sc) = scene.as_ref() {
        srcs.push(("scene".into(), &sc.0, sc.0.width() as u32));
    }
    if let Some(dp) = depth.as_ref() {
        srcs.push(("depth".into(), &dp.0, dp.0.width() as u32));
    }
    let mut out = Vec::new();
    let ce = cb.computeCommandEncoder()?;
    crate::queue::full_barrier(ProtocolObject::from_ref(&*ce));
    for (name, t, tw) in srcs {
        let f = t.pixelFormat();
        let h = t.height() as u32;
        let Some(bpp) = bytes_per_pixel(f) else {
            eprintln!("m4dx: stereo compare: {name} has pixel format {f:?}, not written");
            continue;
        };
        let Some(buf) = Buffer::create(device, (tw * h * bpp) as u64, crate::wire::M4DX_HEAP_READBACK) else { continue };
        // Depth with stencil: the depth plane only (raw f32).
        let opt = if f == MTLPixelFormat::Depth32Float_Stencil8 { MTLBlitOption::DepthFromDepthStencil } else { MTLBlitOption::None };
        unsafe {
            ce.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage_options(
                t,
                0,
                0,
                MTLOrigin { x: 0, y: 0, z: 0 },
                MTLSize { width: tw as usize, height: h as usize, depth: 1 },
                &buf.mtl,
                0,
                (tw * bpp) as usize,
                (tw * h * bpp) as usize,
                opt,
            );
        }
        out.push((name, buf, tw, h, f));
    }
    ce.endEncoding();
    Some(Pending { n, out, off: Mtl(off), last: k / every + 1 == count, _keep: env.into_iter().collect() })
}

fn half(b: u16) -> f32 {
    let s = if b & 0x8000 != 0 { -1.0 } else { 1.0 };
    let e = ((b >> 10) & 0x1f) as i32;
    let m = (b & 0x3ff) as f32;
    s * match e {
        0 => m * 2f32.powi(-24),
        31 => f32::INFINITY,
        _ => (1.0 + m / 1024.0) * 2f32.powi(e - 15),
    }
}

/// RGBA8 of a copied texture (sRGB/linear bytes as stored; float formats clamped to 0..1).
fn rgba8(px: &[u8], f: MTLPixelFormat) -> Vec<u8> {
    let mut o = Vec::with_capacity(px.len());
    match f {
        MTLPixelFormat::BGRA8Unorm | MTLPixelFormat::BGRA8Unorm_sRGB => px.chunks_exact(4).for_each(|p| o.extend([p[2], p[1], p[0], 255])),
        MTLPixelFormat::RGB10A2Unorm | MTLPixelFormat::BGR10A2Unorm => px.chunks_exact(4).for_each(|p| {
            let v = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
            let (a, b, c) = ((v & 0x3ff) >> 2, ((v >> 10) & 0x3ff) >> 2, ((v >> 20) & 0x3ff) >> 2);
            let (r, g, bl) = if f == MTLPixelFormat::RGB10A2Unorm { (a, b, c) } else { (c, b, a) };
            o.extend([r as u8, g as u8, bl as u8, 255]);
        }),
        MTLPixelFormat::RGBA16Float => px.chunks_exact(8).for_each(|p| {
            let c = |i: usize| (half(u16::from_le_bytes([p[i], p[i + 1]])).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            o.extend([c(0), c(2), c(4), 255]);
        }),
        MTLPixelFormat::RG11B10Float => px.chunks_exact(4).for_each(|p| {
            let v = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
            // 11/11/10-bit floats: 5-bit exponent (bias 15), 6/6/5-bit mantissa, no sign.
            let uf = |x: u32, mb: u32| -> u8 {
                let (e, m) = ((x >> mb) as i32, (x & ((1 << mb) - 1)) as f32 / (1 << mb) as f32);
                let f = if e == 0 { m * 2f32.powi(-14) } else { (1.0 + m) * 2f32.powi(e - 15) };
                (f.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
            };
            o.extend([uf(v & 0x7ff, 6), uf((v >> 11) & 0x7ff, 6), uf(v >> 22, 5), 255]);
        }),
        _ => px.chunks_exact(4).for_each(|p| o.extend([p[0], p[1], p[2], 255])),
    }
    o
}

/// After the commit: waits until the GPU is past `last` on the present's timeline `tl`, then writes the PNGs. A debug path:
/// blocking here once is fine. A sequence's dump is kept for `write_held` instead.
#[cold]
pub fn finish(p: Pending, tl: &Arc<crate::gpuevent::Timeline>, last: u64) {
    if seq().0 > 1 {
        let (n, over, max) = (p.n, p.last, max_bytes());
        let bytes = MTLAllocation::allocatedSize(&*p.off.0) as u64 + p.out.iter().map(|o| o.1.mtl.length() as u64).sum::<u64>();
        let room = HELD.lock().unwrap().push((p, std::time::Instant::now(), tl.clone(), last), bytes, max);
        if !room && !over {
            eprintln!("m4dx: stereo compare: the sequence ends early at present {n}: {} MB per present, M4DX_STEREO_COMPARE_MAX_MB={}", bytes >> 20, max >> 20);
        }
        if over || !room {
            end_sequence();
        }
        return;
    }
    write_done(p, tl, last);
}

/// Writes a dump once the GPU is past it, then lets its textures and buffers go. Whether it did.
fn write_done(p: Pending, tl: &crate::gpuevent::Timeline, last: u64) -> bool {
    if !tl.wait(last, 10_000) {
        eprintln!("m4dx: stereo compare: GPU not done after 10 s, present {} not written", p.n);
        std::mem::forget(p); // the GPU may still use its memory
        return false;
    }
    write(&p);
    if let Some(o) = p.out.first() {
        o.1.device.remove_resident(ProtocolObject::from_ref(&*p.off.0));
    }
    true
}

fn write_held(held: Vec<Dump>) {
    let mut t = String::from("present ms_since_previous\n");
    for (i, (p, at, ..)) in held.iter().enumerate() {
        let ms = if i == 0 { 0.0 } else { at.duration_since(held[i - 1].1).as_secs_f64() * 1e3 };
        t += &format!("{} {ms:.1}\n", p.n);
    }
    let _ = std::fs::write(format!("{}-times.txt", prefix()), t);
    let n = held.len();
    let written = held.into_iter().filter_map(|(p, _, tl, last)| write_done(p, &tl, last).then_some(())).count();
    eprintln!("m4dx: stereo compare: sequence written, {written} presents{}", if written < n { format!(" of {n}") } else { String::new() });
}

fn prefix() -> String {
    std::env::var("M4DX_STEREO_COMPARE_PATH").unwrap_or_else(|_| "/tmp/m4dx-stereo-compare".into())
}

fn write(p: &Pending) {
    let prefix = prefix();
    for (name, buf, w, h, f) in &p.out {
        let len = (w * h * bytes_per_pixel(*f).unwrap_or(4)) as usize;
        let px = unsafe { std::slice::from_raw_parts(buf.cpu_ptr as *const u8, len) };
        // Raw: the env map (RG16Float) and RG16Unorm (UE's velocity) as stored.
        if matches!(*f, MTLPixelFormat::RG16Float | MTLPixelFormat::RG16Unorm | MTLPixelFormat::Depth32Float | MTLPixelFormat::Depth32Float_Stencil8) {
            let ext = match *f {
                MTLPixelFormat::RG16Float => "f16",
                MTLPixelFormat::RG16Unorm => "u16",
                _ => "f32",
            };
            let path = PathBuf::from(format!("{prefix}-{}-{name}.{ext}", p.n));
            match std::fs::write(&path, px) {
                Ok(()) => eprintln!("m4dx: stereo compare: {} ({w}x{h}, {f:?})", path.display()),
                Err(e) => eprintln!("m4dx: stereo compare: {} failed: {e}", path.display()),
            }
            continue;
        }
        let path = PathBuf::from(format!("{prefix}-{}-{name}.png", p.n));
        match crate::capture::write_png(&path, *w, *h, &rgba8(px, *f)) {
            Ok(()) => eprintln!("m4dx: stereo compare: {} ({w}x{h}, {f:?})", path.display()),
            Err(e) => eprintln!("m4dx: stereo compare: {} failed: {e}", path.display()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Held;

    #[test]
    fn a_sequence_ends_at_the_memory_limit_and_is_written_once() {
        let mut h = Held::new();
        assert!(h.close().is_none() && !h.closed);
        assert!(h.push(1, 40, 100));
        // A third one would need 120.
        assert!(!h.push(2, 40, 100));
        assert_eq!(h.close(), Some(vec![1, 2]));
        assert!(h.closed && h.close().is_none());
        // One dump above the limit is still kept.
        let mut h = Held::new();
        assert!(!h.push(1, 200, 100));
        assert_eq!(h.close(), Some(vec![1]));
    }
}
