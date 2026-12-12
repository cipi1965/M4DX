// SPDX-License-Identifier: LGPL-3.0-or-later
//! HDR output (`M4DX_HDR=1`, research/hdr.md): the screen's EDR capabilities for IDXGIOutput6::GetDesc1
//! (M4DX_CALL_OUTPUT_HDR) and the CAMetalLayer colour setup behind SetColorSpace1/SetHDRMetaData
//! (M4DX_CALL_SWAPCHAIN_COLORSPACE).
//!
//! DXGI colour space -> layer, the drawable format being the swapchain's own (formats::drawable_format):
//!   G22_NONE_P709    -> no EDR, no metadata, and the colorspace CAMetalLayer gives the pixel format itself
//!                       (sRGB; extended linear sRGB for RGBA16Float): the layer exactly as without M4DX_HDR;
//!   G2084_NONE_P2020 -> RGB10A2Unorm, kCGColorSpaceITUR_2100_PQ, EDR, CAEDRMetadata from the HDR10 metadata;
//!   G10_NONE_P709    -> RGBA16Float, kCGColorSpaceExtendedLinearSRGB, EDR (scRGB: linear, BT.709 primaries).
//! The present pass copies the back buffer 1:1 into a drawable of the same format, so the code values reach
//! Core Animation unchanged; it does the PQ/linear decoding and the tone mapping to the screen's headroom.
//!
//! Nothing here runs without M4DX_HDR=1: dxgi.dll makes neither call then.
use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2::msg_send;
use objc2_core_foundation::{CFRetained, CGRect};
use objc2_core_graphics::CGColorSpace;
use objc2_foundation::NSData;
use objc2_metal::MTLPixelFormat;
use objc2_quartz_core::{CAEDRMetadata, CAMetalLayer};

use crate::wire;

/// DXGI_COLOR_SPACE_TYPE values used here.
pub const CS_G22_P709: u32 = 0; // DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
pub const CS_G10_P709: u32 = 1; // DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709 (scRGB)
pub const CS_G2084_P2020: u32 = 12; // DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 (HDR10)

/// `M4DX_HDR_LOG=1`: every layer change and screen query on stderr.
pub fn log_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("M4DX_HDR_LOG").is_ok_and(|v| v.trim() == "1"))
}

/// The drawable format a DXGI colour space needs, or None for SDR (any format).
pub fn needs_format(cs: u32) -> Option<MTLPixelFormat> {
    match cs {
        CS_G2084_P2020 => Some(MTLPixelFormat::RGB10A2Unorm),
        CS_G10_P709 => Some(MTLPixelFormat::RGBA16Float),
        _ => None,
    }
}

/// HDR10 static metadata as DXGI_HDR_METADATA_HDR10 gives it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Hdr10 {
    /// Red, green, blue, white xy in units of 0.00002.
    pub primaries: [u16; 8],
    /// Nits.
    pub max_mastering: u32,
    /// 0.0001 nits.
    pub min_mastering: u32,
    pub max_cll: u16,
    pub max_fall: u16,
}

/// The swapchain's colour state (PresentState::hdr).
#[derive(Clone, Copy, Debug)]
pub struct State {
    pub color_space: u32,
    pub hdr10: Option<Hdr10>,
    /// A colour-space call has set the layer's colorspace explicitly (M4DX_HDR=1 only). CAMetalLayer then keeps
    /// it across pixel format changes, where it would otherwise pick the new format's default, so ResizeBuffers
    /// has to put the SDR one back itself.
    pub touched: bool,
}

impl Default for State {
    fn default() -> Self {
        State { color_space: CS_G22_P709, hdr10: None, touched: false }
    }
}

/// The colorspace a CAMetalLayer gives itself for `format` (macOS 27.2: sRGB, extended linear sRGB for
/// RGBA16Float; a layer whose colorspace was never set takes the new format's at each setPixelFormat). Asked
/// of a scratch layer rather than hard-coded, so SDR stays whatever macOS does without M4DX_HDR.
fn default_space(format: MTLPixelFormat) -> Option<Retained<CGColorSpace>> {
    let l = CAMetalLayer::new();
    l.setPixelFormat(format);
    l.colorspace()
}

/// Reference white of the EDR mapping: the PQ level (nits) shown at EDR 1.0, as CAEDRMetadata's
/// opticalOutputScale. dxgi.dll reports MaxLuminance as max_potential_edr times this.
pub const OPTICAL_OUTPUT_SCALE: f32 = 100.0;

/// HDR10 metadata as the SEI payloads CAEDRMetadata's display-info form takes, big-endian:
/// mastering display colour volume (ITU-T H.265 D.2.28: display_primaries_x/y[3] u16 in 0.00002 units, in G, B, R
/// order; white_point_x/y u16; max/min_display_mastering_luminance u32 in 0.0001 cd/m2) and content light level
/// information (D.2.35: max_content_light_level, max_pic_average_light_level u16).
fn sei(m: &Hdr10) -> ([u8; 24], [u8; 4]) {
    let p = &m.primaries;
    let mut d = [0u8; 24];
    for (k, c) in [1usize, 2, 0].into_iter().enumerate() {
        d[k * 4..k * 4 + 2].copy_from_slice(&p[c * 2].to_be_bytes());
        d[k * 4 + 2..k * 4 + 4].copy_from_slice(&p[c * 2 + 1].to_be_bytes());
    }
    d[12..14].copy_from_slice(&p[6].to_be_bytes());
    d[14..16].copy_from_slice(&p[7].to_be_bytes());
    d[16..20].copy_from_slice(&m.max_mastering.saturating_mul(10000).to_be_bytes());
    d[20..24].copy_from_slice(&m.min_mastering.to_be_bytes());
    let mut c = [0u8; 4];
    c[0..2].copy_from_slice(&m.max_cll.to_be_bytes());
    c[2..4].copy_from_slice(&m.max_fall.to_be_bytes());
    (d, c)
}

/// CAEDRMetadata for HDR10 metadata, or None when it carries nothing usable (all zero).
fn edr_metadata(m: &Hdr10) -> Option<Retained<CAEDRMetadata>> {
    if m.max_mastering == 0 && m.max_cll == 0 {
        return None;
    }
    let have_primaries = m.primaries.iter().all(|&v| v != 0);
    if !have_primaries || m.max_mastering == 0 {
        // Luminance range only: the content's peak, or its mastering display's.
        let max = if m.max_cll != 0 { m.max_cll as f32 } else { m.max_mastering as f32 };
        let min = m.min_mastering as f32 * 0.0001;
        return Some(CAEDRMetadata::HDR10MetadataWithMinLuminance_maxLuminance_opticalOutputScale(min, max, OPTICAL_OUTPUT_SCALE));
    }
    let (display, content) = sei(m);
    let d = NSData::with_bytes(&display);
    let c = NSData::with_bytes(&content);
    let have_content = m.max_cll != 0 || m.max_fall != 0;
    Some(CAEDRMetadata::HDR10MetadataWithDisplayInfo_contentInfo_opticalOutputScale(
        Some(&d),
        if have_content { Some(&c) } else { None },
        OPTICAL_OUTPUT_SCALE,
    ))
}

fn named_space(pq: bool) -> Option<CFRetained<CGColorSpace>> {
    let name = unsafe { if pq { objc2_core_graphics::kCGColorSpaceITUR_2100_PQ } else { objc2_core_graphics::kCGColorSpaceExtendedLinearSRGB } };
    CGColorSpace::with_name(Some(name))
}

/// Puts `st` on the layer, whose pixel format is `format` (the drawable format). A colour space whose format
/// the drawable doesn't have shows as SDR (the caller resets it). One explicit Core Animation transaction:
/// this runs on a Wine thread, which has no run loop to commit an implicit one.
pub fn apply(layer: &CAMetalLayer, format: MTLPixelFormat, st: &State) {
    let mode = match needs_format(st.color_space) {
        Some(f) if f == format => st.color_space,
        _ => CS_G22_P709,
    };
    let ca = AnyClass::get(c"CATransaction");
    if let Some(ca) = ca {
        let _: () = unsafe { msg_send![ca, begin] };
        let _: () = unsafe { msg_send![ca, setDisableActions: true] };
    }
    match mode {
        CS_G2084_P2020 | CS_G10_P709 => {
            let space = named_space(mode == CS_G2084_P2020);
            layer.setColorspace(space.as_deref());
            layer.setWantsExtendedDynamicRangeContent(true);
            let md = if mode == CS_G2084_P2020 { st.hdr10.as_ref().and_then(edr_metadata) } else { None };
            layer.setEDRMetadata(md.as_deref());
        }
        _ => {
            layer.setEDRMetadata(None);
            layer.setWantsExtendedDynamicRangeContent(false);
            layer.setColorspace(default_space(format).as_deref());
        }
    }
    if let Some(ca) = ca {
        let _: () = unsafe { msg_send![ca, commit] };
    }
    if log_on() {
        let r = read_back(layer);
        eprintln!(
            "m4dx: hdr: layer {:p}: colour space {} -> pixelFormat {} colorspace {} wantsEDR {} EDRMetadata {}{}",
            layer as *const _,
            cs_name(st.color_space),
            fmt_name(r.pixel_format),
            layer_cs_name(r.layer_cs),
            r.wants_edr,
            if r.edr_metadata != 0 { "set" } else { "none" },
            match (mode, st.hdr10) {
                (CS_G2084_P2020, Some(m)) => format!(
                    " (HDR10 mastering {}..{} nits, MaxCLL {}, MaxFALL {}, primaries {:?})",
                    m.min_mastering as f32 * 0.0001,
                    m.max_mastering,
                    m.max_cll,
                    m.max_fall,
                    m.primaries
                ),
                _ => String::new(),
            }
        );
    }
}

/// What the layer has now (the M4DX_CALL_SWAPCHAIN_COLORSPACE out fields).
#[derive(Clone, Copy, Debug, Default)]
pub struct LayerState {
    pub pixel_format: u32,
    pub wants_edr: bool,
    pub layer_cs: u32,
    pub edr_metadata: u32,
}

pub fn read_back(layer: &CAMetalLayer) -> LayerState {
    let cs = layer.colorspace();
    let layer_cs = match cs.as_deref() {
        None => wire::M4DX_LAYER_CS_NONE,
        Some(c) => {
            let name = CGColorSpace::name(Some(c));
            let is = |want: &objc2_core_foundation::CFString| name.as_deref().is_some_and(|n| n == want);
            unsafe {
                if is(objc2_core_graphics::kCGColorSpaceITUR_2100_PQ) {
                    wire::M4DX_LAYER_CS_PQ
                } else if is(objc2_core_graphics::kCGColorSpaceExtendedLinearSRGB) {
                    wire::M4DX_LAYER_CS_LINEAR_SRGB
                } else if is(objc2_core_graphics::kCGColorSpaceSRGB) {
                    wire::M4DX_LAYER_CS_SRGB
                } else {
                    wire::M4DX_LAYER_CS_OTHER
                }
            }
        }
    };
    LayerState {
        pixel_format: layer.pixelFormat().0 as u32,
        wants_edr: layer.wantsExtendedDynamicRangeContent(),
        layer_cs,
        edr_metadata: layer.EDRMetadata().is_some() as u32,
    }
}

pub fn cs_name(cs: u32) -> &'static str {
    match cs {
        CS_G22_P709 => "G22_NONE_P709 (SDR)",
        CS_G10_P709 => "G10_NONE_P709 (scRGB)",
        CS_G2084_P2020 => "G2084_NONE_P2020 (HDR10)",
        _ => "other",
    }
}

fn layer_cs_name(c: u32) -> &'static str {
    match c {
        wire::M4DX_LAYER_CS_NONE => "nil",
        wire::M4DX_LAYER_CS_PQ => "ITUR_2100_PQ",
        wire::M4DX_LAYER_CS_LINEAR_SRGB => "ExtendedLinearSRGB",
        wire::M4DX_LAYER_CS_SRGB => "SRGB",
        _ => "other",
    }
}

fn fmt_name(f: u32) -> String {
    match MTLPixelFormat(f as _) {
        MTLPixelFormat::RGB10A2Unorm => "RGB10A2Unorm".into(),
        MTLPixelFormat::RGBA16Float => "RGBA16Float".into(),
        MTLPixelFormat::BGRA8Unorm => "BGRA8Unorm".into(),
        MTLPixelFormat::BGRA8Unorm_sRGB => "BGRA8Unorm_sRGB".into(),
        _ => format!("{f}"),
    }
}

// ------------------------------------------------------------------------------------------ the screen

/// One screen's EDR capabilities (M4DX_CALL_OUTPUT_HDR).
#[derive(Clone, Copy, Debug, Default)]
pub struct ScreenInfo {
    pub flags: u32,
    pub max_potential_edr: f32,
    pub max_reference_edr: f32,
    pub max_edr: f32,
    pub primaries: [f32; 8],
    pub index: u32,
}

unsafe extern "C" {
    static _dispatch_main_q: u8;
    fn dispatch_async_f(queue: *mut c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
    fn pthread_main_np() -> i32;
}

struct Query {
    rect: [f64; 4],
    done: Mutex<bool>,
    cv: Condvar,
}

extern "C" fn query_main(ctx: *mut c_void) {
    let q = unsafe { Arc::from_raw(ctx as *const Query) };
    store(q.rect, read_screens(q.rect));
    *q.done.lock().unwrap() = true;
    q.cv.notify_all();
}

/// Cache per monitor rect: (when, info).
static CACHE: Mutex<Vec<([f64; 4], Instant, ScreenInfo)>> = Mutex::new(Vec::new());

fn cached(rect: [f64; 4]) -> Option<(Instant, ScreenInfo)> {
    CACHE.lock().unwrap().iter().find(|(r, _, _)| *r == rect).map(|(_, t, i)| (*t, *i))
}

/// Caches `info`; with M4DX_HDR_LOG=1 logs it when it differs from the last (the headroom right now aside).
fn store(rect: [f64; 4], info: ScreenInfo) {
    let mut c = CACHE.lock().unwrap();
    let old = c.iter().position(|(r, _, _)| *r == rect).map(|i| c.swap_remove(i).2);
    c.push((rect, Instant::now(), info));
    drop(c);
    let changed = old.is_none_or(|o| {
        (o.flags, o.index, o.max_potential_edr, o.max_reference_edr, o.primaries) != (info.flags, info.index, info.max_potential_edr, info.max_reference_edr, info.primaries)
    });
    if log_on() && changed {
        eprintln!(
            "m4dx: hdr: screen for monitor ({}, {}) {}x{}: flags {:#x} (found {}, matched {}, EDR {}, ICC primaries {}), index {}, EDR potential {} reference {} now {}, primaries {:?}",
            rect[0], rect[1], rect[2], rect[3], info.flags,
            info.flags & wire::M4DX_OUTPUT_HDR_FOUND != 0,
            info.flags & wire::M4DX_OUTPUT_HDR_MATCHED != 0,
            info.flags & wire::M4DX_OUTPUT_HDR_EDR != 0,
            info.flags & wire::M4DX_OUTPUT_HDR_PRIMARIES != 0,
            info.index, info.max_potential_edr, info.max_reference_edr, info.max_edr, info.primaries
        );
    }
}

/// The screen whose frame is `rect` (Wine's virtual-screen coordinates). NSScreen is read on the main thread
/// (AppKit), queued like macview's work. The first query per monitor waits for it; a Wine thread that the main
/// thread is itself waiting for would deadlock a synchronous dispatch, so after 300 ms it reads from this thread
/// instead. Later queries return the cached result at once (GetDesc1 may be called every frame) and, every 2 s,
/// queue a refresh on the main thread without waiting for it.
pub fn screen_info(rect: [f64; 4]) -> ScreenInfo {
    if AnyClass::get(c"NSScreen").is_none() {
        return ScreenInfo::default();
    }
    let on_main = unsafe { pthread_main_np() } != 0;
    let queue = |q: &Arc<Query>| unsafe {
        dispatch_async_f(&raw const _dispatch_main_q as *mut c_void, Arc::into_raw(q.clone()) as *mut c_void, query_main)
    };
    if let Some((t, info)) = cached(rect) {
        if t.elapsed() >= Duration::from_secs(2) {
            if on_main {
                store(rect, read_screens(rect));
            } else {
                // Mark it fresh now, so one refresh is queued per period.
                if let Some(e) = CACHE.lock().unwrap().iter_mut().find(|(r, _, _)| *r == rect) {
                    e.1 = Instant::now();
                }
                queue(&Arc::new(Query { rect, done: Mutex::new(false), cv: Condvar::new() }));
            }
        }
        return info;
    }
    if on_main {
        store(rect, read_screens(rect));
    } else {
        let q = Arc::new(Query { rect, done: Mutex::new(false), cv: Condvar::new() });
        queue(&q);
        let g = q.done.lock().unwrap();
        let (g, _) = q.cv.wait_timeout_while(g, Duration::from_millis(300), |d| !*d).unwrap();
        if !*g {
            drop(g);
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| eprintln!("m4dx: hdr: main thread busy, reading NSScreen on this thread"));
            store(rect, read_screens(rect));
        }
    }
    cached(rect).map(|(_, i)| i).unwrap_or_default()
}

/// AppKit: NSScreen.screens, the one at `rect`, its EDR values and its colour profile's primaries.
fn read_screens(rect: [f64; 4]) -> ScreenInfo {
    let mut info = ScreenInfo::default();
    let Some(cls) = AnyClass::get(c"NSScreen") else { return info };
    unsafe {
        let screens: *mut AnyObject = msg_send![cls, screens];
        let n: usize = if screens.is_null() { 0 } else { msg_send![screens, count] };
        if n == 0 {
            return info;
        }
        // Wine's virtual screen: the primary (first) screen's top-left is (0, 0), y grows down; in
        // CrossOver's high-resolution mode coordinates are pixels, not points.
        let first: *mut AnyObject = msg_send![screens, objectAtIndex: 0usize];
        let pf: CGRect = msg_send![first, frame];
        let ph = pf.origin.y + pf.size.height;
        let mut pick = None;
        for i in 0..n {
            let s: *mut AnyObject = msg_send![screens, objectAtIndex: i];
            let f: CGRect = msg_send![s, frame];
            let scale: f64 = msg_send![s, backingScaleFactor];
            let win = [f.origin.x, ph - (f.origin.y + f.size.height), f.size.width, f.size.height];
            for k in [1.0, scale] {
                if win.iter().zip(rect.iter()).all(|(a, b)| (a * k - b).abs() < 1.5) {
                    pick = Some(i);
                }
            }
            if pick.is_some() {
                break;
            }
        }
        let (index, matched) = match pick {
            Some(i) => (i, true),
            None => (0, false),
        };
        let s: *mut AnyObject = msg_send![screens, objectAtIndex: index];
        info.index = index as u32;
        info.flags = wire::M4DX_OUTPUT_HDR_FOUND | if matched { wire::M4DX_OUTPUT_HDR_MATCHED } else { 0 };
        let potential: f64 = msg_send![s, maximumPotentialExtendedDynamicRangeColorComponentValue];
        let reference: f64 = msg_send![s, maximumReferenceExtendedDynamicRangeColorComponentValue];
        let now: f64 = msg_send![s, maximumExtendedDynamicRangeColorComponentValue];
        info.max_potential_edr = potential as f32;
        info.max_reference_edr = reference as f32;
        info.max_edr = now as f32;
        if potential > 1.0 {
            info.flags |= wire::M4DX_OUTPUT_HDR_EDR;
        }
        let ns_space: *mut AnyObject = msg_send![s, colorSpace];
        if !ns_space.is_null() {
            let cg: *const CGColorSpace = msg_send![ns_space, CGColorSpace];
            if let Some(cg) = cg.as_ref() {
                if let Some(p) = CGColorSpace::icc_data(Some(cg)).and_then(|d| icc_primaries(&d.to_vec())) {
                    info.primaries = p;
                    info.flags |= wire::M4DX_OUTPUT_HDR_PRIMARIES;
                }
            }
        }
    }
    info
}

// ------------------------------------------------------------------------------------------ ICC profile

fn be32(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(o..o + 4)?.try_into().ok()?))
}

fn s15f16(b: &[u8], o: usize) -> Option<f64> {
    Some(be32(b, o)? as i32 as f64 / 65536.0)
}

fn tag<'a>(icc: &'a [u8], sig: &[u8; 4]) -> Option<&'a [u8]> {
    let n = be32(icc, 128)? as usize;
    for i in 0..n.min(256) {
        let e = 132 + i * 12;
        if icc.get(e..e + 4)? == sig {
            let (off, len) = (be32(icc, e + 4)? as usize, be32(icc, e + 8)? as usize);
            return icc.get(off..off + len);
        }
    }
    None
}

fn xyz_tag(icc: &[u8], sig: &[u8; 4]) -> Option<[f64; 3]> {
    let t = tag(icc, sig)?;
    if t.get(0..4)? != b"XYZ " {
        return None;
    }
    Some([s15f16(t, 8)?, s15f16(t, 12)?, s15f16(t, 16)?])
}

fn inv3(m: [[f64; 3]; 3]) -> Option<[[f64; 3]; 3]> {
    let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1]) - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    if det.abs() < 1e-12 {
        return None;
    }
    let mut r = [[0.0; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            let (a, b) = ((j + 1) % 3, (j + 2) % 3);
            let (c, d) = ((i + 1) % 3, (i + 2) % 3);
            r[i][j] = (m[a][c] * m[b][d] - m[a][d] * m[b][c]) / det;
        }
    }
    Some(r)
}

fn mul(m: &[[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [0, 1, 2].map(|i| m[i][0] * v[0] + m[i][1] * v[1] + m[i][2] * v[2])
}

/// CIE xy of red, green, blue and white of a display (matrix/TRC) ICC profile. The colorant tags are
/// adapted to the D50 PCS; the `chad` tag (v4, and Apple's v2 display profiles) undoes that, giving the
/// display's own primaries and white. Without `chad` the colorants are taken as they are and the white is
/// `wtpt`.
pub fn icc_primaries(icc: &[u8]) -> Option<[f32; 8]> {
    let (r, g, b) = (xyz_tag(icc, b"rXYZ")?, xyz_tag(icc, b"gXYZ")?, xyz_tag(icc, b"bXYZ")?);
    const D50: [f64; 3] = [0.9642, 1.0, 0.8249];
    let chad = tag(icc, b"chad").filter(|t| t.get(0..4) == Some(b"sf32")).and_then(|t| {
        let mut m = [[0.0; 3]; 3];
        for i in 0..9 {
            m[i / 3][i % 3] = s15f16(t, 8 + i * 4)?;
        }
        inv3(m)
    });
    let (r, g, b, w) = match chad {
        Some(inv) => (mul(&inv, r), mul(&inv, g), mul(&inv, b), mul(&inv, D50)),
        None => (r, g, b, xyz_tag(icc, b"wtpt").unwrap_or(D50)),
    };
    let xy = |v: [f64; 3]| {
        let s = v[0] + v[1] + v[2];
        if s.abs() < 1e-9 { None } else { Some([(v[0] / s) as f32, (v[1] / s) as f32]) }
    };
    let (r, g, b, w) = (xy(r)?, xy(g)?, xy(b)?, xy(w)?);
    let out = [r[0], r[1], g[0], g[1], b[0], b[1], w[0], w[1]];
    out.iter().all(|v| (0.0..=1.0).contains(v)).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A v4-style display profile with Display P3 colorants adapted to D50 and a Bradford `chad` (D65 -> D50).
    #[test]
    fn icc_display_p3() {
        let f = |v: f64| ((v * 65536.0).round() as i32 as u32).to_be_bytes();
        let xyz = |v: [f64; 3]| {
            let mut t = b"XYZ \0\0\0\0".to_vec();
            for c in v {
                t.extend_from_slice(&f(c));
            }
            t
        };
        // Display P3, D50-adapted colorants (as in Apple's Display P3.icc).
        let tags: Vec<(&[u8; 4], Vec<u8>)> = vec![
            (b"rXYZ", xyz([0.515102, 0.241182, -0.001050])),
            (b"gXYZ", xyz([0.291965, 0.692236, 0.041882])),
            (b"bXYZ", xyz([0.157153, 0.066582, 0.784073])),
            (b"chad", {
                let mut t = b"sf32\0\0\0\0".to_vec();
                for c in [1.047882, 0.022919, -0.050201, 0.029587, 0.990479, -0.017059, -0.009232, 0.015076, 0.751678] {
                    t.extend_from_slice(&f(c));
                }
                t
            }),
        ];
        let mut icc = vec![0u8; 132 + tags.len() * 12];
        icc[128..132].copy_from_slice(&(tags.len() as u32).to_be_bytes());
        for (i, (sig, data)) in tags.iter().enumerate() {
            let off = icc.len();
            icc.extend_from_slice(data);
            let e = 132 + i * 12;
            icc[e..e + 4].copy_from_slice(*sig);
            icc[e + 4..e + 8].copy_from_slice(&(off as u32).to_be_bytes());
            icc[e + 8..e + 12].copy_from_slice(&(data.len() as u32).to_be_bytes());
        }
        let p = icc_primaries(&icc).expect("primaries");
        let want = [0.680, 0.320, 0.265, 0.690, 0.150, 0.060, 0.3127, 0.3290];
        for (a, b) in p.iter().zip(want) {
            assert!((a - b).abs() < 0.003, "{p:?} vs {want:?}");
        }
    }

    #[test]
    fn sei_layout() {
        let m = Hdr10 { primaries: [35400, 14600, 8500, 39850, 6550, 2300, 15635, 16450], max_mastering: 1000, min_mastering: 10, max_cll: 1000, max_fall: 400 };
        let (d, c) = sei(&m);
        // G first, then B, then R; white; 1000 nits = 10,000,000 in 0.0001 units; 0.001 nits = 10.
        assert_eq!(&d[0..4], &[0x21, 0x34, 0x9b, 0xaa]); // 8500, 39850
        assert_eq!(&d[4..8], &[0x19, 0x96, 0x08, 0xfc]); // 6550, 2300
        assert_eq!(&d[8..12], &[0x8a, 0x48, 0x39, 0x08]); // 35400, 14600
        assert_eq!(&d[12..16], &[0x3d, 0x13, 0x40, 0x42]); // 15635, 16450
        assert_eq!(&d[16..20], &10_000_000u32.to_be_bytes());
        assert_eq!(&d[20..24], &10u32.to_be_bytes());
        assert_eq!(c, [0x03, 0xe8, 0x01, 0x90]);
    }

    #[test]
    fn needs_format_map() {
        assert_eq!(needs_format(CS_G2084_P2020), Some(MTLPixelFormat::RGB10A2Unorm));
        assert_eq!(needs_format(CS_G10_P709), Some(MTLPixelFormat::RGBA16Float));
        assert_eq!(needs_format(CS_G22_P709), None);
    }
}
