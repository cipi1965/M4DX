// SPDX-License-Identifier: LGPL-3.0-or-later
//! Near-plane scan for the stereo modes (`M4DX_STEREO_NEAR_SCAN=1`; local/claude/stereo ideas §1(a)).
//!
//! Reproject linearises the scene depth with a near plane (`M4DX_STEREO_NEAR_CM`, 10). A wrong near plane is a
//! wrong ZPD and depth scale (HZD: true near 20 cm; fixing it took the offline haze 0.759 -> 0.497). The image and
//! the depth buffer alone can't give it (scene and near plane scale together), so this reads it where the game
//! keeps it: the projection in the constants of the depth pass's draws.
//!
//! For draws into the depth texture `stereo_cut` picked (depth writes on), the constant buffers they reference
//! (root CBVs, and the CBV ranges of bound descriptor tables: HZD has no root CBVs at all) are read when
//! CPU-visible, and they and the root constants are tested as 4x4 matrices in 16-float windows, both layouts.
//! Any perspective P, VP or WVP (affine W·V) has its z vector equal to A·(w vector) + B·e4 in its first three
//! components, with the same A, B as P. Orthographic matrices (w vector = e4) are rejected. Reversed depth
//! (near -> 1): n = B/(1-A). Standard depth: n = -B/A for a D3D-style projection, -B/(1+A) for a GL-style one
//! whose vertex shader remaps z (HZD); see `Clip` for how the two are told apart. The w vector of P or a rigid
//! VP has unit length in its first three components; those votes count more.
//!
//! CPU only, sampled: one frame in `M4DX_STEREO_NEAR_EVERY` (60), at most `MAX_VAS` buffers and `WIN` bytes
//! each. Logs one line per scanned frame while the result changes, then every ~10 s. `M4DX_STEREO_NEAR_DUMP=dir`
//! writes every window read (offline analysis).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

use crate::wire;

/// Scan one frame in this many (`M4DX_STEREO_NEAR_EVERY`, 60; replays use a smaller one).
fn every() -> u64 {
    static V: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_STEREO_NEAR_EVERY").ok().and_then(|v| v.trim().parse().ok()).filter(|&n| n > 0).unwrap_or(60))
}
const MAX_VAS: usize = 64;
const WIN: u64 = 4096;

pub fn enabled() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| auto() || std::env::var("M4DX_STEREO_NEAR_SCAN").is_ok_and(|v| v.trim() == "1"))
}

/// `M4DX_STEREO_NEAR_AUTO=1`: reproject uses the scanned near plane (implies the scan).
pub fn auto() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_STEREO_NEAR_AUTO").is_ok_and(|v| v.trim() == "1"))
}

/// Centimetres per view-space unit (`M4DX_STEREO_UNIT_CM`, 100: the game's unit is the metre).
pub fn unit_cm() -> f64 {
    static V: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_STEREO_UNIT_CM").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(100.0))
}

/// The near plane in micro-units, as f32 bits of centimetres; 0 = none yet.
static NEAR_CM: AtomicU32 = AtomicU32::new(0);

/// With `M4DX_STEREO_NEAR_AUTO=1`: the scanned near plane in centimetres, once two scans in a row agreed.
pub fn near_cm() -> Option<f32> {
    if !auto() {
        return None;
    }
    let b = NEAR_CM.load(Ordering::Relaxed);
    (b != 0).then(|| f32::from_bits(b))
}

static FRAME: AtomicU64 = AtomicU64::new(0);
/// Depth convention of the cut's depth texture: 0 unknown, 1 standard, 2 reversed.
static REVERSED: AtomicU32 = AtomicU32::new(0);

#[derive(Default)]
struct Scan {
    /// Buffers already read this frame (by root CBV address).
    seen: Vec<u64>,
    /// Near plane candidates in micro-units of view space (rounded to 0.1 mm if the unit is the metre): count
    /// and how many came from a unit-length w vector. One map per clip-space convention (`Clip`); reversed-Z
    /// candidates go in both (the conventions agree there).
    votes: [HashMap<i64, (u32, u32)>; 2],
    /// Pure projections (unit w vector, no translation along it) whose near plane is round in one
    /// convention only: evidence for D3D / GL.
    evidence: [u32; 2],
    mats: u32,
    draws: u32,
    /// Constant buffer addresses looked up / not in any known buffer / in GPU-only memory / read.
    cbv_seen: u32,
    cbv_nobuf: u32,
    cbv_gpu: u32,
    cbv_read: u32,
    /// Root-constant blocks of 16+ floats tested.
    const_blocks: u32,
    /// CBV descriptors in bound tables at depth draws, and those not readable (heap not CPU-visible, null).
    table_cbvs: u32,
    table_bad: u32,
}

#[derive(Default)]
struct State {
    scan: Option<Scan>,
    last: Option<i64>,
    logged: u32,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// At present (stereo_cut::end_frame): closes the frame, logs a scanned one, arms the next scan.
pub fn end_frame(reversed: Option<bool>) {
    if !enabled() {
        return;
    }
    // M4DX_STEREO_DEPTH_REVERSED=0|1 overrides the cut's guess, as for reproject.
    let reversed = match std::env::var("M4DX_STEREO_DEPTH_REVERSED").ok().as_deref().map(str::trim) {
        Some("0") => Some(false),
        Some("1") => Some(true),
        _ => reversed,
    };
    REVERSED.store(match reversed {
        Some(true) => 2,
        Some(false) => 1,
        None => 0,
    }, Ordering::Relaxed);
    let f = FRAME.fetch_add(1, Ordering::Relaxed) + 1;
    let mut g = STATE.lock().unwrap();
    let st = g.get_or_insert_with(State::default);
    if let Some(s) = st.scan.take() {
        report(st, s, f, reversed);
    }
    if f % every() == 0 {
        st.scan = Some(Scan::default());
    }
}

fn report(st: &mut State, s: Scan, f: u64, reversed: Option<bool>) {
    let (clip, v) = ranked(&s);
    let best = v.first().map(|x| x.0);
    let changed = best != st.last;
    if let (Some(n), false) = (best, changed) {
        // Two scans in a row agree: take it.
        let cm = (n as f64 * 1e-6 * unit_cm()) as f32;
        if NEAR_CM.swap(cm.to_bits(), Ordering::Relaxed) != cm.to_bits() && auto() {
            eprintln!("m4dx: stereo near scan: reproject near plane now {cm} cm");
        }
    }
    st.last = best;
    // The scan armed at a multiple of every() reports one present later.
    if !(changed || st.logged < 4 || (f - 1) % (every() * 10) == 0) {
        return;
    }
    st.logged += 1;
    let top: Vec<String> = v.iter().take(5).map(|(n, (c, u))| format!("{:.4}x{c}({u})", *n as f64 * 1e-6)).collect();
    eprintln!(
        "m4dx: stereo near scan (present {f}): near {} (view units; depth {}, clip {:?}{}: evidence d3d {} gl {}), {} draws, \
         {} perspective matrices; top {}; constant buffers {} (no buffer {}, GPU-only {}, read {}), table CBV refs {} \
         ({} unreadable), root constant blocks {}",
        best.map(|n| format!("{:.4}", n as f64 * 1e-6)).unwrap_or_else(|| "-".into()),
        match reversed {
            Some(true) => "reversed",
            Some(false) => "standard",
            None => "unknown",
        },
        clip,
        if clip_override().is_some() { " (M4DX_STEREO_CLIP)" } else { "" },
        s.evidence[0],
        s.evidence[1],
        s.draws,
        s.mats,
        top.join(" "),
        s.cbv_seen,
        s.cbv_nobuf,
        s.cbv_gpu,
        s.cbv_read,
        s.table_cbvs,
        s.table_bad,
        s.const_blocks
    );
}

/// The convention (override, else the one with more evidence, D3D on a tie) and its near-plane votes, best
/// first: unit-length w votes first, then all votes.
fn ranked(s: &Scan) -> (Clip, Vec<(i64, (u32, u32))>) {
    let clip = clip_override().unwrap_or(if s.evidence[Clip::Gl as usize] > s.evidence[Clip::D3d as usize] { Clip::Gl } else { Clip::D3d });
    let mut v: Vec<(i64, (u32, u32))> = s.votes[clip as usize].iter().map(|(k, x)| (*k, *x)).collect();
    v.sort_by(|a, b| (b.1 .1, b.1 .0, a.0).cmp(&(a.1 .1, a.1 .0, b.0)));
    (clip, v)
}

fn read<T: Copy>(rec: &[u8]) -> Option<T> {
    (rec.len() >= size_of::<T>()).then(|| unsafe { std::ptr::read_unaligned(rec.as_ptr() as *const T) })
}

/// One list on the presenting queue, during a scan frame. `depth_tex`: the cut's depth texture identity
/// (Arc pointer, as stereo_cut's rules), 0 = none known yet (then any depth-writing pass counts). Skipped
/// while the depth convention is unknown.
///
/// Constant buffers come from root CBVs and from the CBV ranges of bound descriptor tables (HZD binds all of
/// its CBVs through tables: no root CBV at all). A table's descriptors are MSC's 24-byte IRDescriptorTableEntry
/// (GPU address first) in the shader-visible heap, which is CPU-visible. The buffers the depth pass's draws
/// reference most often are read first (per-view constants: the projection), within `MAX_VAS` per frame.
pub fn scan_list(bytes: &[u8], depth_tex: usize) {
    let mut g = STATE.lock().unwrap();
    let Some(s) = g.as_mut().and_then(|st| st.scan.as_mut()) else { return };
    let rev = REVERSED.load(Ordering::Relaxed);
    if rev == 0 {
        // No depth pass picked yet (menus, loading): its convention is unknown and anything could vote.
        return;
    }
    let mut cbv: [u64; 16] = [0; 16];
    let mut table: [u64; 16] = [0; 16];
    let mut sig: Option<std::sync::Arc<crate::pipeline::RootSig>> = None;
    // CBV descriptor indices of each table parameter of `sig` (computed on first use).
    let mut sig_cbvs: [Option<Vec<u32>>; 16] = Default::default();
    let mut consts: [[f32; 64]; 4] = [[0.0; 64]; 4];
    let mut consts_n: [u32; 4] = [0; 4];
    let mut consts_dirty: [bool; 4] = [false; 4];
    let mut in_depth = false;
    // Candidate constant buffer addresses of this list's depth draws: how many draws referenced each.
    let mut refs: HashMap<u64, u32> = HashMap::new();
    let mut rest = bytes;
    while let Some(h) = read::<wire::m4dx_cmd_header>(rest) {
        let size = h.size as usize;
        if size < size_of::<wire::m4dx_cmd_header>() || size > rest.len() {
            break;
        }
        let rec = &rest[..size];
        rest = &rest[size..];
        match h.op as u32 {
            wire::M4DX_OP_SET_RENDER_TARGETS => {
                let Some(c) = read::<wire::m4dx_cmd_set_render_targets>(rec) else { continue };
                in_depth = c.has_depth & 1 != 0 && c.has_depth & 2 == 0 && {
                    let t = if c.depth.texture != 0 { unsafe { crate::handles::texture(c.depth.texture) } } else { None };
                    t.is_some_and(|t| depth_tex == 0 || std::sync::Arc::as_ptr(&t) as usize == depth_tex)
                };
            }
            wire::M4DX_OP_SET_ROOT_SIGNATURE => {
                let Some(c) = read::<wire::m4dx_cmd_root_handle>(rec) else { continue };
                if c.compute == 0 {
                    sig = if c.handle != 0 { unsafe { crate::handles::rootsig(c.handle) } } else { None };
                    sig_cbvs = Default::default();
                    cbv = [0; 16];
                    table = [0; 16];
                }
            }
            wire::M4DX_OP_SET_ROOT_TABLE => {
                let Some(c) = read::<wire::m4dx_cmd_root_address>(rec) else { continue };
                if c.compute == 0 && (c.index as usize) < table.len() {
                    table[c.index as usize] = c.gpu_va;
                }
            }
            wire::M4DX_OP_SET_ROOT_DESCRIPTOR => {
                let Some(c) = read::<wire::m4dx_cmd_root_address>(rec) else { continue };
                if c.compute == 0 && (c.index as usize) < cbv.len() {
                    cbv[c.index as usize] = c.gpu_va;
                }
            }
            wire::M4DX_OP_SET_ROOT_CONSTANTS => {
                let Some(c) = read::<wire::m4dx_cmd_root_constants>(rec) else { continue };
                let i = c.index as usize;
                if c.compute != 0 || i >= consts.len() {
                    continue;
                }
                let (o, n) = (c.offset as usize, c.count as usize);
                if o + n <= 64 {
                    for k in 0..n {
                        consts[i][o + k] = f32::from_bits(c.values[k]);
                    }
                    consts_n[i] = consts_n[i].max((o + n) as u32);
                    consts_dirty[i] = true;
                }
            }
            wire::M4DX_OP_DRAW | wire::M4DX_OP_DRAW_INDEXED | wire::M4DX_OP_EXECUTE_INDIRECT if in_depth => {
                s.draws += 1;
                for &va in cbv.iter().filter(|&&va| va != 0) {
                    *refs.entry(va).or_default() += 1;
                }
                if let Some(rs) = &sig {
                    for (i, &t) in table.iter().enumerate() {
                        if t == 0 {
                            continue;
                        }
                        let idx = sig_cbvs[i].get_or_insert_with(|| rs.table_cbvs(i, 8));
                        for &k in idx.iter() {
                            s.table_cbvs += 1;
                            match descriptor_va(t + k as u64 * 24) {
                                Some(va) if va != 0 => *refs.entry(va).or_default() += 1,
                                _ => s.table_bad += 1,
                            }
                        }
                    }
                }
                for i in 0..consts.len() {
                    if consts_dirty[i] && consts_n[i] >= 16 {
                        consts_dirty[i] = false;
                        s.const_blocks += 1;
                        let v = consts[i][..consts_n[i] as usize].to_vec();
                        dump(0xc0_0000 + i as u64, &v);
                        test_windows(s, &v, rev);
                    }
                }
            }
            _ => {}
        }
    }
    let mut refs: Vec<(u64, u32)> = refs.into_iter().filter(|(va, _)| !s.seen.contains(va)).collect();
    refs.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    for (va, _) in refs {
        if s.seen.len() >= MAX_VAS {
            break;
        }
        s.seen.push(va);
        s.cbv_seen += 1;
        let Some((_, start, end, cpu_base)) = crate::uavres::buffer_range(va) else {
            s.cbv_nobuf += 1;
            continue;
        };
        if cpu_base == 0 {
            s.cbv_gpu += 1;
            continue;
        }
        let len = (end - va).min(WIN) as usize & !63;
        if len < 64 {
            continue;
        }
        let mut buf = vec![0f32; len / 4];
        unsafe {
            std::ptr::copy_nonoverlapping((cpu_base + (va - start)) as *const u8, buf.as_mut_ptr() as *mut u8, len);
        }
        s.cbv_read += 1;
        dump(va, &buf);
        test_windows(s, &buf, rev);
    }
}

/// The GPU address in the descriptor (MSC IRDescriptorTableEntry) at heap address `entry`, if the heap is
/// CPU-visible.
fn descriptor_va(entry: u64) -> Option<u64> {
    let (_, start, end, cpu) = crate::uavres::buffer_range(entry)?;
    if cpu == 0 || entry + 24 > end {
        return None;
    }
    Some(unsafe { std::ptr::read_unaligned((cpu + (entry - start)) as *const u64) })
}

/// `M4DX_STEREO_NEAR_DUMP=dir` (offline analysis, replays): every window read goes to `dir/<present>-<va>.f32`.
fn dump(va: u64, f: &[f32]) {
    static DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    let Some(d) = DIR.get_or_init(|| std::env::var_os("M4DX_STEREO_NEAR_DUMP").filter(|v| !v.is_empty()).map(Into::into)) else {
        return;
    };
    let bytes: Vec<u8> = f.iter().flat_map(|x| x.to_le_bytes()).collect();
    let _ = std::fs::create_dir_all(d);
    let _ = std::fs::write(d.join(format!("{}-{va:x}.f32", FRAME.load(Ordering::Relaxed))), bytes);
}

/// Tests every 16-float window at a 4-float step (cbuffer registers), both layouts.
fn test_windows(s: &mut Scan, f: &[f32], rev: u32) {
    let mut i = 0;
    while i + 16 <= f.len() {
        let m = &f[i..i + 16];
        // An affine or orthographic matrix has w vector e4 in its true layout; read in the other layout its
        // translation looks like a w vector. Skip the window if either layout shows e4.
        let e4 = |a: f32, b: f32, c: f32, d: f32| a.abs() < 1e-6 && b.abs() < 1e-6 && c.abs() < 1e-6 && (d - 1.0).abs() < 1e-6;
        if e4(m[3], m[7], m[11], m[15]) || e4(m[12], m[13], m[14], m[15]) {
            i += 4;
            continue;
        }
        for layout in 0..2 {
            // layout 0: z/w vectors are memory columns 2/3; layout 1: memory rows 2/3.
            let at = |r: usize, c: usize| if layout == 0 { m[r * 4 + c] } else { m[c * 4 + r] };
            let z = [at(0, 2), at(1, 2), at(2, 2), at(3, 2)];
            let w = [at(0, 3), at(1, 3), at(2, 3), at(3, 3)];
            let Some(fit) = fit(z, w) else { continue };
            let Some(n) = near_of(&fit, rev) else { continue };
            s.mats += 1;
            for (c, &n) in n.iter().enumerate() {
                let e = s.votes[c].entry((n * 1e4).round() as i64 * 100).or_default();
                e.0 += 1;
                e.1 += fit.unit as u32;
            }
            if fit.pure && n[0] != n[1] {
                if let Some(c) = round_convention(n) {
                    s.evidence[c as usize] += 1;
                }
            }
        }
        i += 4;
    }
}

/// Clip-space convention of a standard-Z projection. D3D: z_clip/w in [0, 1] goes to the depth buffer;
/// n = -B/A. GL: z_clip/w in [-1, 1], which the vertex shader remaps with z' = (z + w)/2 (D3D clips z < 0);
/// the depth then is (1 + A)/2 + B/(2·w_view), so n = -B/(1+A). HZD's depth-pass projection is GL style:
/// A = 1.0000978, B = -0.40002 (n 0.2, far 4096). The matrix alone can't tell the two (A ≈ 1 either way: the
/// near planes differ by a factor (1+A)/A ≈ 2); `round_convention` decides on the roundness of the near plane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Clip {
    D3d = 0,
    Gl = 1,
}

/// `M4DX_STEREO_CLIP=d3d|gl` forces the convention (default: from the evidence, D3D when there is none).
fn clip_override() -> Option<Clip> {
    static V: std::sync::OnceLock<Option<Clip>> = std::sync::OnceLock::new();
    *V.get_or_init(|| match std::env::var("M4DX_STEREO_CLIP").ok()?.trim() {
        "d3d" => Some(Clip::D3d),
        "gl" => Some(Clip::Gl),
        _ => None,
    })
}

/// Relative distance of `x` from the nearest number with two significant digits (0.2, 0.25, 0.1, 4096 -> 4100).
fn roundness(x: f64) -> f64 {
    let e = 10f64.powf(x.log10().floor() - 1.0);
    let q = x / e;
    (q - q.round()).abs() / q
}

/// From a pure projection's two near planes [d3d, gl]: the convention in which it is round (2 significant
/// digits to 2e-5) while the other is clearly not (8x further off). Engines pick near planes like 0.1, 0.2,
/// 0.05; the other convention is off by (A-1)/(A+1) = n/f relative, which float32 resolves for f/n < ~1e5.
/// With an infinite far plane (A = 1) both are round: no evidence.
fn round_convention(n: [f64; 2]) -> Option<Clip> {
    let (d, g) = (roundness(n[0]), roundness(n[1]));
    if g < 2e-5 && g * 8.0 < d {
        Some(Clip::Gl)
    } else if d < 2e-5 && d * 8.0 < g {
        Some(Clip::D3d)
    } else {
        None
    }
}

/// A perspective z/w vector pair: z = A·w + B·e4.
struct Fit {
    a: f64,
    b: f64,
    /// |w.xyz| ≈ 1: P itself or a rigid VP.
    unit: bool,
    /// Also no translation along w (P itself, or a camera-relative rotation-only VP): A and B come out at float
    /// precision, good enough to judge the convention.
    pure: bool,
}

/// z = A·w + B·e4 (first three components exact up to 1e-3 relative), else None.
fn fit(z: [f32; 4], w: [f32; 4]) -> Option<Fit> {
    if z.iter().chain(w.iter()).any(|x| !x.is_finite()) {
        return None;
    }
    let (z, w) = (z.map(|x| x as f64), w.map(|x| x as f64));
    let ww = w[0] * w[0] + w[1] * w[1] + w[2] * w[2];
    if ww < 1e-4 {
        return None; // orthographic (w vector = e4) or empty
    }
    let a = (z[0] * w[0] + z[1] * w[1] + z[2] * w[2]) / ww;
    let res = (0..3).map(|k| (z[k] - a * w[k]).powi(2)).sum::<f64>();
    let zz = z[0] * z[0] + z[1] * z[1] + z[2] * z[2];
    if res > 1e-6 * zz.max(ww) {
        return None;
    }
    let b = z[3] - a * w[3];
    let unit = (ww.sqrt() - 1.0).abs() < 1e-3;
    Some(Fit { a, b, unit, pure: unit && w[3].abs() < 1e-6 })
}

/// The near plane of a fit as [D3D, GL] (`Clip`), for the depth convention `rev` (0 unknown, 1 standard,
/// 2 reversed). Reversed: n = B/(1-A) in both (reversed GL with the remap gives the same depth).
fn near_of(f: &Fit, rev: u32) -> Option<[f64; 2]> {
    let (a, b) = (f.a, f.b);
    if b.abs() < 1e-6 {
        return None;
    }
    // Standard: A >= ~1 (f/(f-n), or (f+n)/(f-n) for GL; f >= 2n), B < 0. Reversed: A in [-0.01, 0.5), B > 0.
    let n = match rev {
        2 | 0 if b > 0.0 && (-0.01..0.5).contains(&a) => [b / (1.0 - a); 2],
        1 | 0 if b < 0.0 && (0.99..=3.0).contains(&a) => [-b / a, -b / (1.0 + a)],
        _ => return None,
    };
    // A real camera: near between 0.1 mm and 10 km in metre-like units.
    if !(1e-4..=1e4).contains(&n[0]) {
        return None;
    }
    Some(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Row-vector perspective (D3D style), memory row-major: z column (0,0,A,B), w column (0,0,1,0).
    fn persp(a: f32, b: f32) -> [f32; 16] {
        [1.2, 0., 0., 0., 0., 2.1, 0., 0., 0., 0., a, 1., 0., 0., b, 0.]
    }
    fn mul(x: &[f32; 16], y: &[f32; 16]) -> [f32; 16] {
        let mut r = [0f32; 16];
        for i in 0..4 {
            for j in 0..4 {
                r[i * 4 + j] = (0..4).map(|k| x[i * 4 + k] * y[k * 4 + j]).sum();
            }
        }
        r
    }
    fn transpose(m: &[f32; 16]) -> [f32; 16] {
        let mut r = [0f32; 16];
        for i in 0..4 {
            for j in 0..4 {
                r[j * 4 + i] = m[i * 4 + j];
            }
        }
        r
    }
    fn best(f: &[f32], rev: u32) -> Option<f64> {
        let mut s = Scan::default();
        test_windows(&mut s, f, rev);
        ranked(&s).1.first().map(|x| x.0 as f64 * 1e-6)
    }

    /// HZD's depth-pass projection (hzd4 capture, row-vector, memory row-major, right-handed, TAA jitter in
    /// [2][1]): GL style, near 0.2, far 4096. The D3D reading would say 0.39998.
    #[test]
    fn hzd_gl_projection() {
        let p = [1.6411948, 0., 0., 0., 0., 2.5389299, 0., 0., -0., 1.25e-3, -1.0000978, -1., 0., 0., -0.40001953, 0.];
        let mut s = Scan::default();
        test_windows(&mut s, &p, 1);
        assert_eq!(s.evidence, [0, 1]);
        let (clip, v) = ranked(&s);
        assert_eq!(clip, Clip::Gl);
        assert!((v[0].0 as f64 * 1e-6 - 0.2).abs() < 2e-4);
        // A view-projection built from it votes for the same near plane, but is no evidence.
        let (c, sn) = (0.6f32, 0.8f32);
        let view = [c, 0., -sn, 0., 0., 1., 0., 0., sn, 0., c, 0., 3., -2., 7., 1.];
        let mut s2 = Scan::default();
        test_windows(&mut s2, &mul(&view, &p), 1);
        assert_eq!(s2.evidence, [0, 0]);
        assert!((s2.votes[1].keys().next().copied().unwrap() as f64 * 1e-6 - 0.2).abs() < 2e-4);
    }

    /// A finite D3D projection (near 0.1, far 1000) is evidence for D3D.
    #[test]
    fn d3d_finite_projection() {
        let (n, f) = (0.1f32, 1000.0f32);
        let mut s = Scan::default();
        test_windows(&mut s, &persp(f / (f - n), -n * f / (f - n)), 1);
        assert_eq!(s.evidence, [1, 0]);
        assert!((best(&persp(f / (f - n), -n * f / (f - n)), 1).unwrap() - 0.1).abs() < 2e-4);
    }

    #[test]
    fn standard_and_reversed() {
        let (n, f) = (0.2f32, 5000.0f32);
        let std = persp(f / (f - n), -n * f / (f - n));
        assert!((best(&std, 1).unwrap() - 0.2).abs() < 1e-3);
        let rev = persp(-n / (f - n), n * f / (f - n));
        assert!((best(&rev, 2).unwrap() - 0.2).abs() < 1e-3);
        let inf = persp(0.0, n);
        assert!((best(&inf, 2).unwrap() - 0.2).abs() < 1e-3);
        assert!((best(&transpose(&inf), 2).unwrap() - 0.2).abs() < 1e-3);
    }

    #[test]
    fn view_projection_and_world_scale() {
        let (c, s) = (0.6f32, 0.8f32);
        // rigid view: rotation about y, translation
        let v = [c, 0., -s, 0., 0., 1., 0., 0., s, 0., c, 0., 3., -2., 7., 1.];
        let w = [2.5, 0., 0., 0., 0., 2.5, 0., 0., 0., 0., 2.5, 0., 1., 1., 1., 1.];
        let p = persp(0.0, 0.2);
        let vp = mul(&v, &p);
        assert!((best(&vp, 2).unwrap() - 0.2).abs() < 1e-3);
        let wvp = mul(&w, &vp);
        assert!((best(&transpose(&wvp), 2).unwrap() - 0.2).abs() < 1e-3);
        // in a buffer at a register offset, next to other data
        let mut buf = vec![0.37f32; 12];
        buf.extend_from_slice(&vp);
        buf.extend_from_slice(&[1.0; 8]);
        assert!((best(&buf, 2).unwrap() - 0.2).abs() < 1e-3);
    }

    #[test]
    fn orthographic_rejected() {
        let o = [0.01, 0., 0., 0., 0., 0.01, 0., 0., 0., 0., 0.001, 0., 0., 0., 0.5, 1.];
        assert!(best(&o, 0).is_none());
        let id = [1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.];
        assert!(best(&id, 0).is_none());
    }
}
