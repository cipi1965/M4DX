// SPDX-License-Identifier: LGPL-3.0-or-later
//! Near-plane scan for the stereo modes (`M4DX_STEREO_NEAR_SCAN=1`; local/claude/stereo ideas §1(a)).
//!
//! Reproject linearises the scene depth with a near plane (`M4DX_STEREO_NEAR_CM`, 10). A wrong near plane is a
//! wrong ZPD and depth scale (HZD: true near 20 cm; fixing it took the offline haze 0.759 -> 0.497). The image and
//! the depth buffer alone can't give it (scene and near plane scale together), so this reads it where the game
//! keeps it: the projection in the constants of the depth pass's draws.
//!
//! For draws into the depth texture `stereo_cut` picked (depth writes on), the 16-float windows of the bound
//! root CBVs (CPU-visible upload memory only) and root constants are tested as 4x4 matrices, both layouts. Any
//! perspective P, VP or WVP (affine W·V) has its z vector equal to A·(w vector) + B·e4 in its first three
//! components, with the same A, B as P; depth = A + B/w_view. Standard depth (near -> 0): n = -B/A; reversed
//! (near -> 1): n = B/(1-A) (A = 0 for reversed infinite). Orthographic matrices (w vector = e4) are rejected.
//! The w vector of P or a rigid VP has unit length in its first three components; those votes count more.
//!
//! CPU only, sampled: one frame in `EVERY` (60), at most `MAX_VAS` buffers and `WIN` bytes each (upload heaps
//! are write-combined: reads are slow, keep them to a few KB). Log-only for now: one line per scanned frame
//! while the result changes, then every ~10 s.
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

use crate::wire;

const EVERY: u64 = 60;
const MAX_VAS: usize = 48;
const WIN: u64 = 1024;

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
fn unit_cm() -> f64 {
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
    /// and how many came from a unit-length w vector.
    votes: HashMap<i64, (u32, u32)>,
    mats: u32,
    draws: u32,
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
    if f % EVERY == 0 {
        st.scan = Some(Scan::default());
    }
}

fn report(st: &mut State, s: Scan, f: u64, reversed: Option<bool>) {
    let mut v: Vec<(i64, (u32, u32))> = s.votes.into_iter().collect();
    // Unit-length w votes first, then all votes.
    v.sort_by(|a, b| (b.1 .1, b.1 .0).cmp(&(a.1 .1, a.1 .0)));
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
    // The scan armed at a multiple of EVERY reports one present later.
    if !(changed || st.logged < 4 || (f - 1) % (EVERY * 10) == 0) {
        return;
    }
    st.logged += 1;
    let top: Vec<String> = v.iter().take(5).map(|(n, (c, u))| format!("{:.4}x{c}({u})", *n as f64 * 1e-6)).collect();
    eprintln!(
        "m4dx: stereo near scan (present {f}): near {} (view units; depth {}), {} draws, {} perspective matrices; top {}",
        best.map(|n| format!("{:.4}", n as f64 * 1e-6)).unwrap_or_else(|| "-".into()),
        match reversed {
            Some(true) => "reversed",
            Some(false) => "standard",
            None => "unknown",
        },
        s.draws,
        s.mats,
        top.join(" ")
    );
}

fn read<T: Copy>(rec: &[u8]) -> Option<T> {
    (rec.len() >= size_of::<T>()).then(|| unsafe { std::ptr::read_unaligned(rec.as_ptr() as *const T) })
}

/// One list on the presenting queue, during a scan frame. `depth_tex`: the cut's depth texture identity
/// (Arc pointer, as stereo_cut's rules), 0 = none known yet (then any depth-writing pass counts).
pub fn scan_list(bytes: &[u8], depth_tex: usize) {
    let mut g = STATE.lock().unwrap();
    let Some(s) = g.as_mut().and_then(|st| st.scan.as_mut()) else { return };
    let rev = REVERSED.load(Ordering::Relaxed);
    let mut cbv: [u64; 16] = [0; 16];
    let mut consts: [[f32; 64]; 4] = [[0.0; 64]; 4];
    let mut consts_n: [u32; 4] = [0; 4];
    let mut consts_dirty: [bool; 4] = [false; 4];
    let mut in_depth = false;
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
                for &va in cbv.iter() {
                    if va == 0 || s.seen.len() >= MAX_VAS || s.seen.contains(&va) {
                        continue;
                    }
                    s.seen.push(va);
                    let Some((_, start, end, cpu_base)) = crate::uavres::buffer_range(va) else { continue };
                    if cpu_base == 0 {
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
                    test_windows(s, &buf, rev);
                }
                for i in 0..consts.len() {
                    if consts_dirty[i] && consts_n[i] >= 16 {
                        consts_dirty[i] = false;
                        let v = consts[i][..consts_n[i] as usize].to_vec();
                        test_windows(s, &v, rev);
                    }
                }
            }
            _ => {}
        }
    }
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
            if let Some((n, unit)) = near_of(z, w, rev) {
                s.mats += 1;
                let e = s.votes.entry((n * 1e4).round() as i64 * 100).or_default();
                e.0 += 1;
                e.1 += unit as u32;
            }
        }
        i += 4;
    }
}

/// z = A·w + B·e4 (first three components exact up to 1e-3 relative): the near plane, and whether |w.xyz| ≈ 1.
fn near_of(z: [f32; 4], w: [f32; 4], rev: u32) -> Option<(f64, bool)> {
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
    if b.abs() < 1e-6 || !(-0.01..=1.01).contains(&a) {
        return None;
    }
    // Standard: A in (0,1], B < 0, n = -B/A. Reversed: A in [-0.01, 0.5), B > 0, n = B/(1-A).
    let n = match rev {
        2 if b > 0.0 => b / (1.0 - a),
        1 if b < 0.0 && a > 0.0 => -b / a,
        0 if b > 0.0 => b / (1.0 - a),
        0 if b < 0.0 && a > 0.0 => -b / a,
        _ => return None,
    };
    // A real camera: near between 1 mm and 100 m in metres-like units; the whole range is plausible otherwise.
    if !(1e-4..=1e4).contains(&n) {
        return None;
    }
    Some((n, (ww.sqrt() - 1.0).abs() < 1e-3))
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
        s.votes.into_iter().max_by_key(|x| (x.1 .1, x.1 .0)).map(|x| x.0 as f64 * 1e-6)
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
