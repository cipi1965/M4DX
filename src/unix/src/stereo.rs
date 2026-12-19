// SPDX-License-Identifier: LGPL-3.0-or-later
//! Stereo 3D groundwork (research/stereo.md). Step 1a: the frame trace.
//!
//! `M4DX_STEREO_TRACE=N` logs the passes of every presented frame kN+1 in GPU submission order: one line
//! per render pass (colour targets, depth and whether it is read-only, draws), plus copies, clears,
//! resolves and dispatch runs. The back buffers are marked `BB`. The trace is read from the command
//! streams at ExecuteCommandLists, so it is independent of how and when the lists were encoded, and
//! costs nothing when the variable is unset (one relaxed atomic load per submit).
//! Output: `M4DX_STEREO_TRACE_PATH`-<frame>.txt (default prefix /tmp/m4dx-stereo-trace).
//! It is the data for choosing the cut between the 3D scene and the UI, which both stereo modes need.
use std::fmt::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::wire;

/// `M4DX_STEREO` (research/stereo.md): unset or 0 = off. `mono`, `reproject`, `sbs`: the output is full
/// side by side, two eyes wide, once the PE side has made the game see one eye (src/dxgi/stereo_win.cpp,
/// M4DX_CALL_STEREO_OUTPUT). `mono` shows the same 2D image in both eyes, `reproject` makes the eyes at present
/// (stereo_reproject.rs, with the UI cut of stereo_cut.rs); `sbs` is still 2D in both eyes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Off,
    Mono,
    Reproject,
    Sbs,
}

pub fn mode() -> Mode {
    static M: std::sync::OnceLock<Mode> = std::sync::OnceLock::new();
    *M.get_or_init(|| match std::env::var("M4DX_STEREO").as_deref() {
        Err(_) | Ok("") | Ok("0") => Mode::Off,
        Ok("reproject") => Mode::Reproject,
        Ok("sbs") => Mode::Sbs,
        Ok("mono") | Ok("1") => Mode::Mono,
        Ok(v) => {
            eprintln!("m4dx: stereo: unknown M4DX_STEREO={v} (mono, reproject, sbs): mono");
            Mode::Mono
        }
    })
}

/// Eyes side by side in the drawable. 1 until the PE side reports its stereo output geometry
/// (`set_output`), which it only does with M4DX_STEREO set and an SBS monitor found: the drawable never
/// gets wider than what the game was told. One relaxed load per present.
static EYES: AtomicU32 = AtomicU32::new(1);

#[inline]
pub fn eyes() -> u32 {
    EYES.load(Ordering::Relaxed)
}

/// The disparity model both stereo modes use (sfstereo's): disparity d = max_disp * clamp(1 - zpd / w, -pop, 1) as a
/// fraction of the eye's width, w the view depth (sbs: the vertex's clip w; reproject: from the scene depth), with a
/// smooth roll-off of the pop-out side when knee > 0. The left eye is the game's camera and the right eye carries the
/// whole disparity, unless `left_share` (reproject only) moves part of it to the left eye (0.5 = sfstereo's split).
/// Env: `M4DX_STEREO_MAX_DISP` (default 0.0162 = orthostereo at 63 mm IPD on the 389 cm wide VITURE Beast image; or
/// `M4DX_STEREO_IPD` mm / `M4DX_STEREO_SCREEN_CM`, times `M4DX_STEREO_DEPTH` %), `M4DX_STEREO_ZPD` (view units, metres
/// in most games, default 4; values above 50 are taken as the old reproject centimetres), `M4DX_STEREO_POP` (alias
/// `M4DX_STEREO_POPOUT`, default 0.35), `M4DX_STEREO_KNEE` (default 1; 0 = hard clamp), `M4DX_STEREO_LEFT_SHARE`.
pub struct Model {
    pub max_disp: f32,
    pub zpd: f32,
    /// The zero-parallax distance as a multiple of the game's near plane (`M4DX_STEREO_ZPD_NEAR`, default 20), used
    /// unless `M4DX_STEREO_ZPD` or `M4DX_STEREO_UNIT_CM` is set: unit-free, so it is the same in metre (Decima) and
    /// centimetre (UE) games. reproject: zpd = this x near; sbs: from the vertex's clip z (dxilconv STEREO_REL).
    pub zpd_near: Option<f32>,
    pub pop: f32,
    pub knee: f32,
    pub left_share: f32,
}

pub fn model() -> &'static Model {
    static M: std::sync::OnceLock<Model> = std::sync::OnceLock::new();
    M.get_or_init(|| {
        let f = |k: &str| std::env::var(k).ok().and_then(|v| v.trim().parse::<f32>().ok());
        let ortho = f("M4DX_STEREO_IPD").unwrap_or(63.0) / 10.0 / f("M4DX_STEREO_SCREEN_CM").unwrap_or(389.0).max(1.0);
        let max_disp = f("M4DX_STEREO_MAX_DISP").unwrap_or(ortho) * f("M4DX_STEREO_DEPTH").unwrap_or(100.0) / 100.0;
        let mut zpd = f("M4DX_STEREO_ZPD").unwrap_or(4.0);
        if zpd > 50.0 {
            eprintln!("m4dx: stereo: M4DX_STEREO_ZPD={zpd} read as centimetres (the old reproject unit): {} view units", zpd / 100.0);
            zpd /= 100.0;
        }
        let absolute = std::env::var_os("M4DX_STEREO_ZPD").is_some() || std::env::var_os("M4DX_STEREO_UNIT_CM").is_some();
        let m = Model {
            max_disp,
            zpd,
            zpd_near: (!absolute).then(|| f("M4DX_STEREO_ZPD_NEAR").unwrap_or(20.0).max(0.0)),
            pop: f("M4DX_STEREO_POP").or_else(|| f("M4DX_STEREO_POPOUT")).unwrap_or(0.35),
            knee: f("M4DX_STEREO_KNEE").unwrap_or(1.0).max(0.0),
            left_share: f("M4DX_STEREO_LEFT_SHARE").unwrap_or(0.0).clamp(0.0, 1.0),
        };
        match m.zpd_near {
            Some(z) => eprintln!("m4dx: stereo model: max_disp {:.4} of the eye width, zpd {z} x the near plane, pop {}, knee {}, left share {}", m.max_disp, m.pop, m.knee, m.left_share),
            None => eprintln!("m4dx: stereo model: max_disp {:.4} of the eye width, zpd {} view units, pop {}, knee {}, left share {}", m.max_disp, m.zpd, m.pop, m.knee, m.left_share),
        }
        m
    })
}

/// M4DX_CALL_STEREO_OUTPUT: dxgi.dll's user32 hooks are on (before its first swapchain).
pub fn set_output(p: &wire::m4dx_stereo_output_params) {
    let m = mode();
    eprintln!(
        "m4dx: stereo: PE side: monitor {}x{} at {},{} looks {}x{} to the game, {} user32 imports patched",
        p.monitor_w, p.monitor_h, p.monitor_x, p.monitor_y, p.eye_w, p.monitor_h, p.hooks
    );
    if m == Mode::Off || p.eyes != 2 {
        eprintln!("m4dx: stereo: unix side has M4DX_STEREO off (or eyes={}): output stays one eye wide", p.eyes);
        return;
    }
    EYES.store(2, Ordering::Relaxed);
    let todo = if m == Mode::Sbs { " (right eye: every camera pass again, research/stereo.md section 4)" } else { "" };
    eprintln!("m4dx: stereo: {m:?}, side-by-side output two eyes wide{todo}");
}

/// What Queue::submit must call into (bits): HOOK_TRACE while a frame is being traced, HOOK_CUT with the
/// stereo UI cut on (stereo_cut.rs). Zero: one relaxed load per submit and nothing else.
static HOOKS: AtomicU32 = AtomicU32::new(0);
pub const HOOK_TRACE: u32 = 1;
pub const HOOK_CUT: u32 = 2;

#[inline]
pub fn hooked() -> bool {
    HOOKS.load(Ordering::Relaxed) != 0
}

pub fn set_hook(bit: u32, on: bool) {
    if on {
        HOOKS.fetch_or(bit, Ordering::AcqRel);
    } else {
        HOOKS.fetch_and(!bit, Ordering::AcqRel);
    }
}

/// The trace was active (and is now off).
fn trace_stop() -> bool {
    HOOKS.fetch_and(!HOOK_TRACE, Ordering::AcqRel) & HOOK_TRACE != 0
}

struct Trace {
    out: String,
    lists: u32,
    /// Back buffers (Texture pointers) of the swapchain that started the trace.
    back: Vec<usize>,
    /// Short ids for texture pointers, in first-seen order.
    ids: Vec<usize>,
}

static TRACE: Mutex<Option<Trace>> = Mutex::new(None);

fn trace_frame() -> Option<u64> {
    static F: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *F.get_or_init(|| std::env::var("M4DX_STEREO_TRACE").ok().and_then(|v| v.parse().ok()))
}

/// Called at every Present (`Swapchain::present_now`, in present order) after the frame is submitted.
/// Counts the presented frames itself (with M4DX_PRESENT_ASYNC the caller's frame number runs ahead of
/// the queue thread); starts a trace after every frame kN and writes it out after frame kN+1. Unset:
/// one load of a cached value, nothing else (the back buffers are not even locked).
#[inline]
pub fn on_present(back: &Mutex<Vec<std::sync::Arc<crate::device::Texture>>>) {
    if let Some(n) = trace_frame() {
        if n != 0 {
            present_traced(n, back);
        }
    }
}

#[cold]
fn present_traced(n: u64, back: &Mutex<Vec<std::sync::Arc<crate::device::Texture>>>) {
    static FRAMES: AtomicU64 = AtomicU64::new(0);
    let frame = FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
    if frame % n == 0 {
        let back = back.lock().unwrap().iter().map(|t| std::sync::Arc::as_ptr(t) as usize).collect();
        *TRACE.lock().unwrap() = Some(Trace { out: String::new(), lists: 0, back, ids: Vec::new() });
        set_hook(HOOK_TRACE, true);
    } else if frame % n == 1 && trace_stop() {
        if let Some(t) = TRACE.lock().unwrap().take() {
            let prefix = std::env::var("M4DX_STEREO_TRACE_PATH").unwrap_or_else(|_| "/tmp/m4dx-stereo-trace".into());
            let path = format!("{prefix}-{frame}.txt");
            let mut s = format!("m4dx stereo trace: frame {frame} ({} lists)\n", t.lists);
            s.push_str(&t.out);
            match std::fs::write(&path, s) {
                Ok(()) => eprintln!("m4dx: stereo trace of frame {frame} written to {path}"),
                Err(e) => eprintln!("m4dx: stereo trace to {path} failed: {e}"),
            }
        }
    }
}

/// Called by Queue::submit (when `hooked`) with the streams of one ExecuteCommandLists, in order.
pub fn on_submit(streams: &[&[u8]]) {
    if HOOKS.load(Ordering::Relaxed) & HOOK_TRACE != 0 {
        record(streams);
    }
}

#[cold]
fn record(streams: &[&[u8]]) {
    let mut g = TRACE.lock().unwrap();
    let Some(t) = g.as_mut() else { return };
    for s in streams {
        t.lists += 1;
        let l = t.lists;
        let _ = writeln!(t.out, "list {l}");
        list(t, s);
    }
}

impl Trace {
    fn tex(&mut self, h: u64) -> String {
        if h == 0 {
            return "-".into();
        }
        let Some(tex) = (unsafe { crate::handles::texture(h) }) else { return format!("?{h:x}") };
        let p = std::sync::Arc::as_ptr(&tex) as usize;
        let id = match self.ids.iter().position(|&x| x == p) {
            Some(i) => i,
            None => {
                self.ids.push(p);
                self.ids.len() - 1
            }
        };
        let bb = if self.back.contains(&p) { " BB" } else { "" };
        format!("t{id}:{}x{}:f{}{bb}", tex.width, tex.height, tex.dxgi_format)
    }
}

#[derive(Default)]
struct Pass {
    open: bool,
    desc: String,
    draws: u32,
    indexed: u32,
    indirect: u32,
}

fn flush_pass(t: &mut Trace, p: &mut Pass) {
    if p.open && (p.draws + p.indexed + p.indirect) > 0 {
        let _ = writeln!(t.out, "  pass {} draws={} indexed={} indirect={}", p.desc, p.draws, p.indexed, p.indirect);
    }
    p.draws = 0;
    p.indexed = 0;
    p.indirect = 0;
}

fn read<T: Copy>(rec: &[u8]) -> Option<T> {
    (rec.len() >= size_of::<T>()).then(|| unsafe { std::ptr::read_unaligned(rec.as_ptr() as *const T) })
}

fn list(t: &mut Trace, mut bytes: &[u8]) {
    let mut p = Pass::default();
    let mut dispatches = 0u32;
    let note_dispatches = |t: &mut Trace, d: &mut u32| {
        if *d > 0 {
            let _ = writeln!(t.out, "  dispatch x{d}");
            *d = 0;
        }
    };
    while let Some(h) = read::<wire::m4dx_cmd_header>(bytes) {
        let size = h.size as usize;
        if size < size_of::<wire::m4dx_cmd_header>() || size > bytes.len() {
            let _ = writeln!(t.out, "  (corrupt stream)");
            return;
        }
        let rec = &bytes[..size];
        bytes = &bytes[size..];
        match h.op as u32 {
            wire::M4DX_OP_SET_RENDER_TARGETS => {
                let Some(c) = read::<wire::m4dx_cmd_set_render_targets>(rec) else { continue };
                flush_pass(t, &mut p);
                let mut d = String::from("[");
                for i in 0..c.count.min(8) as usize {
                    if i > 0 {
                        d.push(' ');
                    }
                    d.push_str(&t.tex(c.rt[i].texture));
                }
                d.push(']');
                if c.has_depth & 1 != 0 {
                    let ro = if c.has_depth & 2 != 0 { " ro" } else { "" };
                    let _ = write!(d, " depth {}{ro}", t.tex(c.depth.texture));
                }
                p.open = true;
                p.desc = d;
            }
            wire::M4DX_OP_DRAW => {
                note_dispatches(t, &mut dispatches);
                p.draws += 1;
            }
            wire::M4DX_OP_DRAW_INDEXED => {
                note_dispatches(t, &mut dispatches);
                p.indexed += 1;
            }
            wire::M4DX_OP_EXECUTE_INDIRECT => {
                note_dispatches(t, &mut dispatches);
                p.indirect += 1;
            }
            wire::M4DX_OP_DISPATCH => {
                flush_pass(t, &mut p);
                dispatches += 1;
            }
            wire::M4DX_OP_COPY_TEXTURE => {
                let Some(c) = read::<wire::m4dx_cmd_copy_texture>(rec) else { continue };
                flush_pass(t, &mut p);
                note_dispatches(t, &mut dispatches);
                let (s, d) = (t.tex(c.src), t.tex(c.dst));
                let _ = writeln!(t.out, "  copy {s} -> {d}");
            }
            wire::M4DX_OP_RESOLVE => {
                let Some(c) = read::<wire::m4dx_cmd_resolve>(rec) else { continue };
                flush_pass(t, &mut p);
                note_dispatches(t, &mut dispatches);
                let (s, d) = (t.tex(c.src), t.tex(c.dst));
                let _ = writeln!(t.out, "  resolve {s} -> {d}");
            }
            wire::M4DX_OP_CLEAR_RTV => {
                let Some(c) = read::<wire::m4dx_cmd_clear_rtv>(rec) else { continue };
                flush_pass(t, &mut p);
                note_dispatches(t, &mut dispatches);
                let s = t.tex(c.texture);
                let _ = writeln!(t.out, "  clear_rtv {s}");
            }
            // Textures made shader-readable: the inputs of the passes that follow (descriptor tables
            // hold GPU resource IDs, which can't be mapped back to textures cheaply; the transitions can).
            wire::M4DX_OP_BARRIER => {
                let Some(c) = read::<wire::m4dx_cmd_barrier>(rec) else { continue };
                const SRV: u32 = 0x40 | 0x80; // NON_PIXEL_SHADER_RESOURCE | PIXEL_SHADER_RESOURCE
                if c.texture != 0 && c.state_after & SRV != 0 && c.state_before & SRV == 0 {
                    flush_pass(t, &mut p);
                    note_dispatches(t, &mut dispatches);
                    let s = t.tex(c.texture);
                    let _ = writeln!(t.out, "  srv {s} (from {:#x})", c.state_before);
                }
            }
            wire::M4DX_OP_CLEAR_DSV => {
                let Some(c) = read::<wire::m4dx_cmd_clear_dsv>(rec) else { continue };
                flush_pass(t, &mut p);
                note_dispatches(t, &mut dispatches);
                let s = t.tex(c.texture);
                let _ = writeln!(t.out, "  clear_dsv {s}");
            }
            _ => {}
        }
    }
    flush_pass(t, &mut p);
    note_dispatches(t, &mut dispatches);
}
