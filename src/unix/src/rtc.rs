// SPDX-License-Identifier: LGPL-3.0-or-later
//! M4DX_RT_COMPRESS: keep RENDER_TARGET|UNORDERED_ACCESS colour textures losslessly compressed on GPUs
//! where MTLTextureUsageShaderWrite turns compression off (Apple8 M2 Pro, Apple9 M4; not the M5 Max:
//! research/rt_compress.md, research/fix_pfv.md).
//!
//! D3D12 gives a texture created with ALLOW_UNORDERED_ACCESS UAV access at any time, so M4DX creates it
//! with ShaderWrite (and PixelFormatView), and on those GPUs every such render target is written and read
//! uncompressed. Most never become UAVs (HZD hzd4: 117 of 136 RT+UAV textures). With this flag:
//!
//! - **Candidates**: fully typed 2D colour textures with RENDER_TARGET and UNORDERED_ACCESS, single-sampled,
//!   not ALLOW_SIMULTANEOUS_ACCESS (those may reach a UAV state without a barrier), not CPU-visible, whose
//!   format family no allowed view reinterprets (formats::family_views_differ), not R9G9B9E5 or R32 integer.
//! - **Profile** (`Profile`, a small text file per application, like the PSO cache): which candidates were
//!   seen, which ever entered UNORDERED_ACCESS (or had a UAV clear), and which a draw sampled while
//!   rendering into them (feedback). A candidate is keyed by its shape and its creation ordinal among
//!   candidates of that shape in the process. It is created **compressed** (no ShaderWrite, no
//!   PixelFormatView) only if an earlier session saw it and it was never a UAV or a feedback target.
//!   Everything else keeps today's usage. The first session therefore changes nothing on the GPU; it
//!   only learns.
//! - **Twin** (correctness on a misprediction): a compressed texture gets a ShaderWrite twin (today's
//!   usage, uncompressed, committed) when its first UAV view is created or it first enters a UAV state.
//!   UAV views point at the twin (m4dx_view_create_params.uav); SRVs, RTVs and copies use the texture.
//!   A transition into UNORDERED_ACCESS copies the subresource texture -> twin, one out of it copies it
//!   back (queue.rs `rtc_barrier`; per subresource, after the barrier's prior work, before later work).
//!   D3D12 lets a non-simultaneous-access texture be accessed only as a UAV while in that state, so the
//!   twin holds the contents exactly while UAVs can see them. The profile then records the UAV use, and
//!   the next session creates that texture with ShaderWrite.
//! - **Feedback**: a draw whose pixel shader may sample one of the textures it renders to (the 320x200
//!   RGBA16F history target in HZD; it misrenders when compressed, research/tex_compression.md) marks
//!   the texture; unresolvable bindings count as "may". Checked on the first 4096 draws into each
//!   candidate (FEEDBACK_CHECKS), in every session, compressed or not;
//!   one that is compressed already is logged (it may misrender until the next session).
//! - **Placement**: GetResourceAllocationInfo reports the larger of the two layouts for candidates, so
//!   either fits wherever the application places it.
//!
//! `M4DX_RT_COMPRESS`: unset/0 off (nothing changes); 1 on where ShaderWrite loses compression (a
//! heapTextureSizeAndAlign probe at the first texture creation); 2 on regardless of the probe (to test
//! on GPUs that keep compression with ShaderWrite, e.g. the M5 Max, where dropping PixelFormatView then
//! makes the difference); 3 like 2 but every candidate is compressed whatever the profile says (stress
//! test of the twin path; still records). `M4DX_RT_COMPRESS_PROFILE=<file>` sets the profile path
//! (default `~/Library/Caches/M4DX/rtc/<exe>.txt`). `M4DX_RT_COMPRESS_LOG=1` logs each candidate's
//! decision with the heap size and alignment of both layouts (the reliable compression signal).
//!
//! **`M4DX_RT_COMPRESS_SELF=1`** (opt-in, needs the queue threads: M4DX_ENCODE_ASYNC=queue, the default): a compressed
//! target that a draw reads while rendering into it no longer misrenders, so marks don't have to keep textures
//! uncompressed for good. D3D12 forbids such a read (RENDER_TARGET is a write-only state), but games do it.
//! - Before a draw into a compressed target: may one of its shader stages read the bound mip and slices? Bindings that
//!   can't be resolved count as yes. Lists are encoded after ExecuteCommandLists, so the descriptors are final.
//! - That check reads the draw's descriptors, which costs CPU time (`Rtc::watch`): every draw is checked only for targets
//!   marked as read by such a draw, in this session or an earlier one. The others: the first FEEDBACK_CHECKS draws of the
//!   session, then one draw of SAMPLE, another one each frame, so that every draw of a repeating frame is met within SAMPLE
//!   frames. The first hit marks the target. A game without such draws pays next to nothing, without a setting. A texture is
//!   never compressed in its first session, which is watched too, so the marks usually exist before they are needed. What is
//!   left: a read that begins after the first draws of a later session may misrender for up to SAMPLE frames, once.
//! - If so, the open pass ends, the subresource is copied into the twin and the pass draws into the twin; when the pass ends
//!   the twin is copied back before anything else runs (queue.rs `self_reads`, `redirect`). The draw's reads see the
//!   target as it was before the pass, never half-written tiles, and nothing it reads is being written.
//! - The twin is made together with the texture; without memory for it the texture isn't compressed.
//! - A profile of its own (`<exe>.self.txt`): only textures that often need their twin (UAV states or self-reads in at
//!   least one of eight frames that draw into them, once there are AGE_MIN of those) stay uncompressed, for the next
//!   HEAVY_SESSIONS sessions, then it tries again. That decides speed only. A frame is a Present of any swap chain
//!   (without presents: FRAME_MS of time). Uncompressed ones are checked for self-reads in one frame of SAMPLE.
//! - Not covered: a later pass or dispatch that reads the target without D3D12's barrier out of RENDER_TARGET (as today).
//!
//! Profiles and M4DX_DXBC_BINDINGS: feedback bits are sticky, and what the feedback check can resolve depends
//! on that flag (sig::dxbc_decl_bindings). Without it, every pixel shader whose SM 4/5 bytecode has no RDEF
//! (Unreal Engine 4) counts as sampling every attachment, so a profile learned without it marks nearly every
//! candidate of such a game as a feedback target, for good. With `M4DX_DXBC_BINDINGS` >= 1 the default profile
//! is therefore a separate file, `<exe>.decl.txt`, learned from scratch (its first session only learns); turning
//! the flag off again goes back to `<exe>.txt`, whose bits are still right for that mode. An explicit
//! `M4DX_RT_COMPRESS_PROFILE` is used as given: give each mode its own file (A/B arms).
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::*;

use crate::device::{Device, Mtl, TexShape};
use crate::wire;

/// M4DX_RT_COMPRESS: 0 off, 1 where ShaderWrite loses compression, 2 always, 3 always and ignore the profile.
/// Unset (or anything else) is 1, the default since 2026-12-08 (M2 Pro live HZD +6.3 % fps).
pub fn mode() -> u8 {
    static V: OnceLock<u8> = OnceLock::new();
    *V.get_or_init(|| match std::env::var("M4DX_RT_COMPRESS").as_deref() {
        Ok("0") => 0,
        Ok("2") => 2,
        Ok("3") => 3,
        _ => 1,
    })
}

/// M4DX_RT_COMPRESS_SELF=1 (module doc). Off with lists encoded at Close: descriptors may still change after that.
pub fn self_on() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| {
        let want = std::env::var("M4DX_RT_COMPRESS_SELF").is_ok_and(|v| v.trim() == "1");
        let on = want && mode() != 0 && crate::encode_pool::deferred_submit();
        if want {
            eprintln!("m4dx: M4DX_RT_COMPRESS_SELF=1: {}", if on { "on" } else { "off (needs M4DX_RT_COMPRESS and M4DX_ENCODE_ASYNC=queue)" });
        }
        on
    })
}

fn log_on() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_RT_COMPRESS_LOG").is_ok_and(|v| !v.is_empty() && v != "0"))
}

/// `M4DX_RT_COMPRESS_ONLY=<dxgi>:<w>x<h>[,...]` (diagnostic): exactly the candidates of these shapes are compressed,
/// whatever the profile says. Independent of creation order, so a frame capture made with it replays with the same layouts.
fn only() -> Option<&'static [(u32, u32, u32)]> {
    static V: OnceLock<Option<Vec<(u32, u32, u32)>>> = OnceLock::new();
    V.get_or_init(|| {
        let v = std::env::var("M4DX_RT_COMPRESS_ONLY").ok()?;
        Some(v.split(',').filter_map(|e| {
            let (f, wh) = e.trim().split_once(':')?;
            let (w, h) = wh.split_once('x')?;
            Some((f.parse().ok()?, w.parse().ok()?, h.parse().ok()?))
        }).collect())
    }).as_deref()
}

static ACTIVE: OnceLock<bool> = OnceLock::new();

/// The flag applies on this device (decided once, at the first call).
pub fn active(dev: &ProtocolObject<dyn MTLDevice>) -> bool {
    let m = mode();
    if m == 0 {
        return false;
    }
    *ACTIVE.get_or_init(|| {
        let p = probe(dev);
        let loses = p.sw != p.plain;
        let on = m >= 2 || loses;
        eprintln!(
            "m4dx: M4DX_RT_COMPRESS={m}: {} ShaderWrite {} lossless compression (RGBA16F 1024x1024 heap size/align: RT|Read {}/{}, +ShaderWrite {}/{}, +PixelFormatView {}/{}): {}; profile {}",
            dev.name(),
            if loses { "loses" } else { "keeps" },
            p.plain.0, p.plain.1, p.sw.0, p.sw.1, p.pfv.0, p.pfv.1,
            if on { "on" } else { "off (mode 2 forces it)" },
            profile_path().map_or("(none: no HOME)".to_string(), |p| p.display().to_string()),
        );
        on
    })
}

/// `active` once decided (hot paths after the first texture creation); false before.
pub fn on() -> bool {
    ACTIVE.get().copied().unwrap_or(false)
}

struct Probe {
    plain: (usize, usize),
    sw: (usize, usize),
    pfv: (usize, usize),
}

fn size_align(dev: &ProtocolObject<dyn MTLDevice>, desc: &MTLTextureDescriptor) -> (usize, usize) {
    desc.setStorageMode(MTLStorageMode::Private);
    let sa = dev.heapTextureSizeAndAlignWithDescriptor(desc);
    (sa.size, sa.align)
}

fn probe(dev: &ProtocolObject<dyn MTLDevice>) -> Probe {
    let size = |usage: MTLTextureUsage| {
        let d = MTLTextureDescriptor::new();
        d.setTextureType(MTLTextureType::Type2D);
        d.setPixelFormat(MTLPixelFormat::RGBA16Float);
        unsafe {
            d.setWidth(1024);
            d.setHeight(1024);
        }
        d.setUsage(usage);
        size_align(dev, &d)
    };
    let base = MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead;
    Probe { plain: size(base), sw: size(base | MTLTextureUsage::ShaderWrite), pfv: size(base | MTLTextureUsage::PixelFormatView) }
}

/// Whether a texture of this shape may be created compressed (module doc, "Candidates").
pub fn candidate(s: &TexShape) -> bool {
    let f = s.flags;
    let need = wire::M4DX_TEXTURE_RENDER_TARGET | wire::M4DX_TEXTURE_UNORDERED;
    let deny = wire::M4DX_TEXTURE_DEPTH_STENCIL | wire::M4DX_TEXTURE_CPU_ACCESS | wire::M4DX_TEXTURE_SIMULTANEOUS;
    if f & need != need || f & deny != 0 || s.samples > 1 || s.dimension != 3 || s.dxgi_format == 67 || crate::formats::is_typeless(s.dxgi_format) {
        return false;
    }
    let Some(base) = crate::formats::texture_format(s.dxgi_format, false) else { return false };
    !crate::formats::is_depth(base)
        && !matches!(base, MTLPixelFormat::R32Uint | MTLPixelFormat::R32Sint)
        && !crate::formats::family_views_differ(s.dxgi_format, base)
}

/// GetResourceAllocationInfo for a candidate: the larger size and alignment of the two layouts.
pub fn allocation_size_align(dev: &ProtocolObject<dyn MTLDevice>, s: &TexShape) -> Option<(usize, usize)> {
    if !active(dev) || !candidate(s) {
        return None;
    }
    let (a, ..) = s.descriptor_with(false)?;
    let (b, ..) = s.descriptor_with(true)?;
    let (x, y) = (size_align(dev, &a), size_align(dev, &b));
    Some((x.0.max(y.0), x.1.max(y.1)))
}

/// The profile key of a candidate's shape (its creation parameters).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Key {
    dxgi: u32,
    w: u32,
    h: u32,
    array: u32,
    mips: u32,
    flags: u32,
}

impl Key {
    fn of(s: &TexShape) -> Key {
        Key { dxgi: s.dxgi_format, w: s.width, h: s.height, array: s.depth_or_array.max(1), mips: s.mips.max(1), flags: s.flags }
    }
    fn fmt(&self) -> String {
        format!("{} {} {} {} {} {}", self.dxgi, self.w, self.h, self.array, self.mips, self.flags)
    }
    fn parse<'a>(it: &mut impl Iterator<Item = &'a str>) -> Option<Key> {
        let mut n = || it.next()?.parse::<u32>().ok();
        Some(Key { dxgi: n()?, w: n()?, h: n()?, array: n()?, mips: n()?, flags: n()? })
    }
}

const SEEN: u8 = 1;
const UAV: u8 = 2;
const FB: u8 = 4;
/// M4DX_RT_COMPRESS_SELF: needed its twin so often that compressing it doesn't pay.
const HEAVY: u8 = 8;
/// Sessions a HEAVY mark lasts after the last session that set it.
const HEAVY_SESSIONS: u32 = 8;
/// Frames a texture must have been used in before that is decided: how it is used while a level loads says little.
/// Only frames that use it count: menus and loading screens are most of a session's presents (HZD: 80-90 %).
const AGE_MIN: u32 = 300;
/// Uncompressed textures are checked for self-reads in one of this many frames, which then counts for all of them.
/// Odd: targets that swap every second frame are met in both roles.
const SAMPLE: u32 = 17;
/// Frames between two looks at the marks (`evaluate`).
const LOOK: u32 = 120;
/// Without a Present for NO_PRESENT_MS, ExecuteCommandLists calls count a frame every FRAME_MS.
const NO_PRESENT_MS: u64 = 500;
const FRAME_MS: u64 = 16;

/// Frames so far (`frame`), and when the last Present and the last frame were (ms).
static FRAME: AtomicU32 = AtomicU32::new(0);
static LAST_PRESENT: AtomicU64 = AtomicU64::new(0);
static LAST_FRAME: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    static T0: OnceLock<std::time::Instant> = OnceLock::new();
    T0.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// Whether a texture that needed its twin in `events` of the `frames` that used it is better left uncompressed.
fn heavy(events: u32, frames: u32) -> bool {
    frames >= AGE_MIN && events.saturating_mul(8) >= frames
}

/// Whether draw `n` of frame `frame` into an unmarked target is checked: each `n` once in SAMPLE frames.
fn sampled(n: u32, frame: u32) -> bool {
    n.wrapping_add(frame % SAMPLE) % SAMPLE == 0
}

/// Whether an ExecuteCommandLists call at `now` counts as a frame: only for an application that doesn't present.
fn frame_without_present(now: u64, last_present: u64, last_frame: u64) -> bool {
    now.saturating_sub(last_present) >= NO_PRESENT_MS && now.saturating_sub(last_frame) >= FRAME_MS
}

/// How often a texture needed (or, uncompressed, would have needed) its twin in this session.
struct Use {
    events: u32,
    /// Frames that used it (Rtc::used).
    frames: Arc<AtomicU32>,
    /// The profile's HEAVY bit and sessions left before this session's mark, and whether that is set.
    before: (bool, u32),
    marked: bool,
}

/// Present, of any swap chain on any queue: a frame.
pub fn present() {
    if self_on() {
        let now = now_ms();
        LAST_PRESENT.store(now, Ordering::Relaxed);
        frame(now);
    }
}

fn frame(now: u64) {
    LAST_FRAME.store(now, Ordering::Relaxed);
    let f = FRAME.fetch_add(1, Ordering::Relaxed) + 1;
    if f % LOOK == 0 && on() && profile().lock().unwrap_or_else(|e| e.into_inner()).evaluate() {
        DIRTY.store(true, Ordering::Relaxed);
    }
}

struct Profile {
    path: Option<PathBuf>,
    /// (shape, ordinal) -> SEEN | UAV | FB.
    ent: HashMap<(Key, u32), u8>,
    /// Sessions the entry's HEAVY mark has left.
    left: HashMap<(Key, u32), u32>,
    /// M4DX_RT_COMPRESS_SELF: this session's textures that needed their twin at least once.
    uses: HashMap<(Key, u32), Use>,
    /// Candidates of each shape created so far in this process.
    ord: HashMap<Key, u32>,
    last_write: std::time::Instant,
}

static DIRTY: AtomicBool = AtomicBool::new(false);

fn profile_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("M4DX_RT_COMPRESS_PROFILE").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let name = exe_name();
    // M4DX_DXBC_BINDINGS: its own profile (module doc, "Profiles and M4DX_DXBC_BINDINGS").
    let mode = if crate::sig::dxbc_decl_bindings() >= 1 { ".decl" } else { "" };
    let own = if self_on() { ".self" } else { "" };
    Some(PathBuf::from(std::env::var_os("HOME")?).join("Library/Caches/M4DX/rtc").join(format!("{name}{mode}{own}.txt")))
}

/// The application's name, usable in a file name: the Windows executable when it is among the arguments (Wine), else
/// this process's.
pub(crate) fn exe_name() -> String {
    let exe = std::env::args()
        .filter(|a| a.to_ascii_lowercase().ends_with(".exe"))
        .last()
        .map(|a| a.rsplit(['\\', '/']).next().unwrap_or("").to_string())
        .or_else(|| std::env::current_exe().ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())))
        .unwrap_or_else(|| "unknown".into());
    exe.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).collect()
}

fn profile() -> &'static Mutex<Profile> {
    static P: OnceLock<Mutex<Profile>> = OnceLock::new();
    P.get_or_init(|| {
        let path = profile_path();
        let mut p = Profile { path, ent: HashMap::new(), left: HashMap::new(), uses: HashMap::new(), ord: HashMap::new(), last_write: std::time::Instant::now() };
        if let Some(text) = p.path.as_ref().and_then(|f| std::fs::read_to_string(f).ok()) {
            for line in text.lines() {
                let mut it = line.split_whitespace();
                match it.next() {
                    Some("t") => {
                        let Some(k) = Key::parse(&mut it) else { continue };
                        let (Some(o), Some(b)) = (it.next().and_then(|v| v.parse().ok()), it.next().and_then(|v| v.parse::<u8>().ok())) else { continue };
                        *p.ent.entry((k, o)).or_default() |= b & (SEEN | UAV | FB | HEAVY);
                        if let (true, Some(n)) = (b & HEAVY != 0, it.next().and_then(|v| v.parse().ok())) {
                            p.left.insert((k, o), n);
                        }
                    }
                    _ => {}
                }
            }
        }
        let count = |bit: u8| p.ent.values().filter(|b| *b & bit != 0).count();
        eprintln!("m4dx: M4DX_RT_COMPRESS profile: {} textures known ({} used as UAVs, {} feedback targets)", p.ent.len(), count(UAV), count(FB));
        Mutex::new(p)
    })
}

impl Profile {
    /// A frame in which the texture needed its twin (counts as `n` frames).
    fn note_use(&mut self, id: (Key, u32), frames: &Arc<AtomicU32>, n: u32) {
        let before = (self.ent.get(&id).is_some_and(|b| b & HEAVY != 0), self.left.get(&id).copied().unwrap_or(0));
        let u = self.uses.entry(id).or_insert(Use { events: 0, frames: frames.clone(), before, marked: false });
        u.events = u.events.saturating_add(n);
    }

    /// Sets this session's HEAVY marks by what the textures did so far, and takes back those that no longer
    /// hold. Whether something changed.
    fn evaluate(&mut self) -> bool {
        let mut changed = false;
        for (id, u) in &mut self.uses {
            let frames = u.frames.load(Ordering::Relaxed);
            let mark = heavy(u.events, frames);
            if mark == u.marked {
                continue;
            }
            u.marked = mark;
            changed = true;
            let bits = self.ent.entry(*id).or_default();
            if mark {
                *bits |= SEEN | HEAVY;
                self.left.insert(*id, HEAVY_SESSIONS);
            } else {
                *bits = if u.before.0 { *bits | HEAVY } else { *bits & !HEAVY };
                self.left.insert(*id, u.before.1);
            }
            eprintln!(
                "m4dx: M4DX_RT_COMPRESS_SELF: {}x{} dxgi {} #{} needs its twin in {} of {frames} frames: {}",
                id.0.w, id.0.h, id.0.dxgi, id.1, u.events, if mark { "uncompressed from the next session" } else { "the mark is taken back" }
            );
        }
        changed
    }

    fn write(&mut self) {
        let Some(path) = self.path.clone() else { return };
        let mut out = String::from("# M4DX_RT_COMPRESS profile v1 (src/unix/src/rtc.rs): t dxgi w h array mips flags ordinal bits (1 seen, 2 uav, 4 feedback, 8 heavy: + sessions left)\n");
        let mut ent: Vec<_> = self.ent.iter().collect();
        ent.sort_by_key(|((k, o), _)| (k.dxgi, k.w, k.h, k.array, k.mips, k.flags, *o));
        for ((k, o), b) in ent {
            let left = if b & HEAVY != 0 { format!(" {}", self.left.get(&(*k, *o)).copied().unwrap_or(HEAVY_SESSIONS)) } else { String::new() };
            out.push_str(&format!("t {} {o} {b}{left}\n", k.fmt()));
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Atomic: a temporary file next to it, renamed over it.
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        if std::fs::write(&tmp, out).is_ok() && std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        self.last_write = std::time::Instant::now();
    }
}

/// Writes the profile if it changed: now with `force`, else at most once a second (called per ExecuteCommandLists).
pub fn flush(force: bool) {
    if !force && self_on() {
        let now = now_ms();
        if frame_without_present(now, LAST_PRESENT.load(Ordering::Relaxed), LAST_FRAME.load(Ordering::Relaxed)) {
            frame(now);
        }
    }
    if !DIRTY.load(Ordering::Relaxed) {
        return;
    }
    let mut p = profile().lock().unwrap_or_else(|e| e.into_inner());
    if force || p.last_write.elapsed() >= std::time::Duration::from_secs(1) {
        DIRTY.store(false, Ordering::Relaxed);
        p.write();
    }
}

#[cfg(test)]
thread_local! {
    /// Twins can't be allocated on this thread.
    pub static NO_MEMORY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A candidate texture's state (device::Texture::rtc).
pub struct Rtc {
    key: Key,
    ord: u32,
    shape: TexShape,
    /// Created without ShaderWrite and PixelFormatView: UAV access goes through the twin.
    pub compressed: bool,
    twin: OnceLock<Option<Mtl<ProtocolObject<dyn MTLTexture>>>>,
    /// UAV / feedback already recorded for this texture.
    noted: AtomicU8,
    /// Draws checked for feedback so far (FEEDBACK_CHECKS at most).
    checks: AtomicU32,
    /// The twin seen through other formats (an sRGB render-target view).
    twin_views: Mutex<Vec<(MTLPixelFormat, Mtl<ProtocolObject<dyn MTLTexture>>)>>,
    /// M4DX_RT_COMPRESS_SELF: FRAME at creation; the frames that used it (drawn into, UAV state); the last of them and
    /// the last with a UAV state or self-read, + 1 (0: none yet).
    born: u32,
    frames: Arc<AtomicU32>,
    last_used: AtomicU32,
    last_event: AtomicU32,
    /// M4DX_RT_COMPRESS_SELF: the profile has it as read by a draw that renders into it; draws into it this frame (`watch`).
    marked: bool,
    draws: AtomicU32,
}

/// Draws rendering into a texture that are checked for feedback: a few frames of a busy target, many of a
/// target drawn a few times a frame; the check costs ~0.5 ms CPU per HZD frame while it runs on every draw.
const FEEDBACK_CHECKS: u32 = 4096;

/// Frame replay (bin/replay.rs): the decision for the next candidate texture, instead of the profile's.
/// 0 none, 1 ShaderWrite, 2 compressed. Creation order differs from the live run's there, so ordinals mean nothing.
pub static FORCE: AtomicU8 = AtomicU8::new(0);

/// Whether a texture with these profile bits is created compressed.
fn compress(bits: u8, self_on: bool) -> bool {
    let against = if self_on { HEAVY } else { UAV | FB };
    bits & SEEN != 0 && bits & against == 0
}

/// The decision for a texture about to be created with shape `s` (None: not a candidate or flag off).
pub fn decide(dev: &ProtocolObject<dyn MTLDevice>, s: &TexShape) -> Option<Rtc> {
    if !active(dev) || !candidate(s) {
        return None;
    }
    let key = Key::of(s);
    let forced = FORCE.swap(0, Ordering::Relaxed);
    if forced != 0 {
        return Some(Rtc { key, ord: u32::MAX, shape: *s, compressed: forced == 2, twin: OnceLock::new(), noted: AtomicU8::new(0), checks: AtomicU32::new(0), born: FRAME.load(Ordering::Relaxed), twin_views: Default::default(), frames: Default::default(), last_used: AtomicU32::new(0), last_event: AtomicU32::new(0), marked: false, draws: AtomicU32::new(0) });
    }
    let mut p = profile().lock().unwrap_or_else(|e| e.into_inner());
    let ord = {
        let n = p.ord.entry(key).or_default();
        *n += 1;
        *n - 1
    };
    let bits = p.ent.get(&(key, ord)).copied().unwrap_or(0);
    let compressed = match only() {
        Some(l) => l.iter().any(|&(f, w, h)| (f, w, h) == (s.dxgi_format, s.width, s.height)),
        None => mode() == 3 || compress(bits, self_on()),
    };
    if bits & HEAVY != 0 {
        // One session less; the mark comes back if the texture still needs its twin often.
        let left = p.left.get(&(key, ord)).copied().unwrap_or(HEAVY_SESSIONS);
        if left <= 1 {
            p.ent.insert((key, ord), bits & !HEAVY);
        }
        p.left.insert((key, ord), left.saturating_sub(1));
        DIRTY.store(true, Ordering::Relaxed);
    }
    if bits & SEEN == 0 {
        p.ent.insert((key, ord), bits | SEEN);
        DIRTY.store(true, Ordering::Relaxed);
    }
    drop(p);
    if log_on() {
        let sz = |c: bool| s.descriptor_with(c).map(|(d, ..)| size_align(dev, &d)).unwrap_or_default();
        let (a, b) = (sz(true), sz(false));
        eprintln!(
            "m4dx rtc: {}x{} dxgi {} mips {} array {} #{ord}: {} (profile {}{}{}{}); heap size/align without ShaderWrite {}/{}, with {}/{}{}",
            s.width, s.height, s.dxgi_format, s.mips.max(1), s.depth_or_array.max(1),
            if compressed { "compressed" } else { "ShaderWrite" },
            if bits & SEEN != 0 { "seen" } else { "new" },
            if bits & UAV != 0 { ", uav" } else { "" },
            if bits & FB != 0 { ", feedback" } else { "" },
            if bits & HEAVY != 0 { ", heavy" } else { "" },
            a.0, a.1, b.0, b.1,
            if a.0 == b.0 { " (same: this GPU keeps compression with ShaderWrite)" } else { "" },
        );
    }
    Some(Rtc { key, ord, shape: *s, compressed, twin: OnceLock::new(), noted: AtomicU8::new(0), checks: AtomicU32::new(0), born: FRAME.load(Ordering::Relaxed), twin_views: Default::default(), frames: Default::default(), last_used: AtomicU32::new(0), last_event: AtomicU32::new(0), marked: bits & FB != 0, draws: AtomicU32::new(0) })
}

impl Rtc {
    /// The ShaderWrite twin of a compressed texture (created on first use; None if not compressed or
    /// creation failed, which then logs once: UAV accesses would hit the compressed texture).
    pub fn twin(&self, device: &Device) -> Option<&ProtocolObject<dyn MTLTexture>> {
        if !self.compressed {
            return None;
        }
        self.twin
            .get_or_init(|| {
                let (desc, ..) = self.shape.descriptor_with(false)?;
                desc.setStorageMode(MTLStorageMode::Private);
                let t = device.mtl.newTextureWithDescriptor(&desc);
                #[cfg(test)]
                let t = t.filter(|_| !NO_MEMORY.get());
                match &t {
                    Some(t) => {
                        device.add_resident(ProtocolObject::from_ref(&**t));
                        crate::stats::count(crate::stats::RTC_TWINS, 1);
                        if log_on() {
                            eprintln!("m4dx rtc: twin for {}x{} dxgi {} #{}", self.shape.width, self.shape.height, self.shape.dxgi_format, self.ord);
                        }
                    }
                    None => {
                        static ONCE: std::sync::Once = std::sync::Once::new();
                        ONCE.call_once(|| eprintln!("m4dx: M4DX_RT_COMPRESS: no ShaderWrite twin could be created"));
                    }
                }
                t.map(Mtl)
            })
            .as_deref()
    }

    /// M4DX_RT_COMPRESS_SELF, for a texture about to be created: compressed only with a twin to fall back on. Later there
    /// would be no way out: the texture's ID is in the application's descriptors.
    pub fn twin_or_uncompressed(&mut self, device: &Device) {
        if self.compressed && self.twin(device).is_none() {
            self.compressed = false;
            eprintln!("m4dx: M4DX_RT_COMPRESS_SELF: no memory for the twin of {}x{} dxgi {}: not compressed", self.shape.width, self.shape.height, self.shape.dxgi_format);
        }
    }

    /// The twin to attach for a render-target view in `dxgi_format` (as device::Texture::attachment).
    pub fn twin_attachment(&self, dxgi_format: u32) -> Option<Retained<ProtocolObject<dyn MTLTexture>>> {
        let t = self.twin.get()?.as_ref()?;
        let Some(fmt) = crate::formats::mtl_format(dxgi_format).filter(|f| *f != t.pixelFormat()) else { return Some(t.0.clone()) };
        let mut views = self.twin_views.lock().unwrap();
        if let Some((_, v)) = views.iter().find(|(f, _)| *f == fmt) {
            return Some(v.0.clone());
        }
        let Some(v) = t.newTextureViewWithPixelFormat(fmt) else { return Some(t.0.clone()) };
        views.push((fmt, Mtl(v.clone())));
        Some(v)
    }

    /// The twin if it exists (no creation).
    pub fn twin_if_created(&self) -> Option<&ProtocolObject<dyn MTLTexture>> {
        self.twin.get().and_then(|t| t.as_deref())
    }

    /// The texture entered UNORDERED_ACCESS or had a UAV clear: the next session keeps ShaderWrite.
    pub fn note_uav(&self) {
        self.note_event(1);
        if self.noted.fetch_or(UAV, Ordering::Relaxed) & UAV != 0 {
            return;
        }
        let changed = {
            let mut p = profile().lock().unwrap_or_else(|e| e.into_inner());
            let e = p.ent.entry((self.key, self.ord)).or_default();
            let old = *e;
            *e |= SEEN | UAV;
            old != *e
        };
        if !changed && !self.compressed {
            return;
        }
        DIRTY.store(true, Ordering::Relaxed);
        if self.compressed || log_on() {
            eprintln!(
                "m4dx: M4DX_RT_COMPRESS: {}x{} dxgi {} #{} used as a UAV{}",
                self.shape.width, self.shape.height, self.shape.dxgi_format, self.ord,
                if self.compressed && self_on() { " while compressed: through its twin (copies)" } else if self.compressed { " while compressed: through its twin (copies) this session, ShaderWrite from the next" } else { "" }
            );
        }
        flush(true);
    }

    /// A draw may sample this texture while rendering into it: never compressed again.
    pub fn note_feedback(&self, unresolved: bool) {
        // Compressed ones are checked at every draw, others in one frame of SAMPLE.
        self.note_event(if self.compressed { 1 } else { SAMPLE });
        if self.noted.fetch_or(FB, Ordering::Relaxed) & FB != 0 {
            return;
        }
        let new = {
            let mut p = profile().lock().unwrap_or_else(|e| e.into_inner());
            let e = p.ent.entry((self.key, self.ord)).or_default();
            let old = *e;
            *e |= SEEN | FB;
            old != *e
        };
        if !new {
            return;
        }
        DIRTY.store(true, Ordering::Relaxed);
        if self_on() {
            if self.compressed || log_on() {
                eprintln!(
                    "m4dx: M4DX_RT_COMPRESS_SELF: a draw {} {}x{} dxgi {} #{} while rendering into it{}",
                    if unresolved { "may sample (unresolved bindings)" } else { "samples" },
                    self.shape.width, self.shape.height, self.shape.dxgi_format, self.ord,
                    if self.compressed { ": such passes draw into its twin" } else { "" },
                );
            }
            return;
        }
        eprintln!(
            "m4dx: M4DX_RT_COMPRESS: a draw {} {}x{} dxgi {} #{} while rendering into it{}: kept uncompressed from the next session",
            if unresolved { "may sample (unresolved bindings)" } else { "samples" },
            self.shape.width, self.shape.height, self.shape.dxgi_format, self.ord,
            if self.compressed { " (compressed this session: may misrender)" } else { "" },
        );
        flush(true);
    }

    /// M4DX_RT_COMPRESS_SELF: this frame uses the texture (a pass draws into it, or a UAV state).
    pub fn used(&self) {
        if self_on() {
            let f = FRAME.load(Ordering::Relaxed).wrapping_add(1);
            if self.last_used.swap(f, Ordering::Relaxed) != f {
                self.frames.fetch_add(1, Ordering::Relaxed);
                self.draws.store(0, Ordering::Relaxed);
            }
        }
    }

    /// M4DX_RT_COMPRESS_SELF: whether some draw is known to read the texture while rendering into it.
    pub fn is_marked(&self) -> bool {
        self.marked || self.noted.load(Ordering::Relaxed) & FB != 0
    }

    /// M4DX_RT_COMPRESS_SELF: whether to check this draw into the compressed texture for such a read (module doc).
    pub fn watch(&self) -> bool {
        self.is_marked()
            || self.checks.load(Ordering::Relaxed) < FEEDBACK_CHECKS && self.checks.fetch_add(1, Ordering::Relaxed) < FEEDBACK_CHECKS
            || sampled(self.draws.fetch_add(1, Ordering::Relaxed), FRAME.load(Ordering::Relaxed))
    }

    /// M4DX_RT_COMPRESS_SELF: this frame the texture needs (or, uncompressed, would have needed) its twin; counts as `n` frames.
    fn note_event(&self, n: u32) {
        if !self_on() || self.ord == u32::MAX {
            return;
        }
        self.used();
        let f = FRAME.load(Ordering::Relaxed).wrapping_add(1);
        if self.last_event.swap(f, Ordering::Relaxed) != f {
            profile().lock().unwrap_or_else(|e| e.into_inner()).note_use((self.key, self.ord), &self.frames, n);
        }
    }

    /// Whether this draw should check the texture for feedback: not recorded yet, and within the first
    /// FEEDBACK_CHECKS draws into it.
    pub fn feedback_check(&self) -> bool {
        // M4DX_RT_COMPRESS_SELF: how often counts, not only whether.
        if self_on() {
            return FRAME.load(Ordering::Relaxed).wrapping_sub(self.born) % SAMPLE == 0;
        }
        self.noted.load(Ordering::Relaxed) & FB == 0 && self.checks.load(Ordering::Relaxed) < FEEDBACK_CHECKS && self.checks.fetch_add(1, Ordering::Relaxed) < FEEDBACK_CHECKS
    }

    /// (mip, first layer, layers) of D3D12 subresource `sub` (0xffffffff: everything) of a texture with
    /// `mips` levels and `layers` array layers; None if out of range.
    pub fn subresource(sub: u32, mips: u32, layers: u32) -> Option<Option<(u32, u32)>> {
        if sub == u32::MAX {
            return Some(None);
        }
        let (mips, layers) = (mips.max(1), layers.max(1));
        let (mip, layer) = (sub % mips, sub / mips);
        (layer < layers).then_some(Some((mip, layer)))
    }
}

/// Views (and whole-texture IDs) of candidate textures: resource ID -> (texture handle, first mip, mips,
/// first layer, layers), for the subresource-exact feedback check.
type ViewRange = (u64, u32, u32, u32, u32);
fn views() -> &'static std::sync::RwLock<HashMap<u64, ViewRange>> {
    static V: OnceLock<std::sync::RwLock<HashMap<u64, ViewRange>>> = OnceLock::new();
    V.get_or_init(Default::default)
}

/// A view (or the whole texture) with resource ID `id` of candidate texture `handle` was handed out.
pub fn note_view(id: u64, handle: u64, mip: u32, mips: u32, layer: u32, layers: u32) {
    views().write().unwrap_or_else(|e| e.into_inner()).insert(id, (handle, mip, mips.max(1), layer, layers.max(1)));
}

/// The resource ID is going away.
pub fn forget_view(id: u64) {
    views().write().unwrap_or_else(|e| e.into_inner()).remove(&id);
}

/// Whether one of the resource IDs `ids` (a draw's pixel-shader bindings, uavres::resolve_ids; ANY =
/// unknown) is a view of texture `handle` overlapping render-target view (mip, layer, layers).
/// (any, exact): an unknown binding, a view that overlaps.
pub fn feedback(ids: &[u64], handle: u64, mip: u32, layer: u32, layers: u32) -> (bool, bool) {
    if ids.contains(&crate::uavres::ANY) {
        return (true, false);
    }
    let v = views().read().unwrap_or_else(|e| e.into_inner());
    let layers = layers.max(1);
    let hit = ids.iter().any(|id| {
        v.get(id).is_some_and(|&(h, m0, nm, l0, nl)| h == handle && mip >= m0 && mip < m0.saturating_add(nm) && layer < l0.saturating_add(nl) && l0 < layer.saturating_add(layers))
    });
    (false, hit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subresources() {
        assert_eq!(Rtc::subresource(u32::MAX, 7, 6), Some(None));
        assert_eq!(Rtc::subresource(0, 7, 6), Some(Some((0, 0))));
        assert_eq!(Rtc::subresource(8, 7, 6), Some(Some((1, 1))));
        assert_eq!(Rtc::subresource(41, 7, 6), Some(Some((6, 5))));
        // Plane 1 or past the array: out of range for a colour texture.
        assert_eq!(Rtc::subresource(42, 7, 6), None);
    }

    #[test]
    fn feedback_ranges() {
        note_view(0x1001, 7, 0, 1, 0, 1);
        note_view(0x1002, 7, 1, 2, 0, 6);
        note_view(0x1003, 8, 0, 1, 0, 1);
        assert_eq!(feedback(&[0x1001], 7, 0, 0, 1), (false, true));
        // Another mip of the same texture, another texture, an unknown ID: no feedback.
        assert_eq!(feedback(&[0x1001, 0x1003, 0x9999], 7, 1, 0, 1), (false, false));
        assert_eq!(feedback(&[0x1002], 7, 2, 5, 1), (false, true));
        assert_eq!(feedback(&[0x1002], 7, 0, 5, 1), (false, false));
        assert_eq!(feedback(&[0x1003, crate::uavres::ANY], 7, 0, 0, 1), (true, false));
        forget_view(0x1001);
        assert_eq!(feedback(&[0x1001], 7, 0, 0, 1), (false, false));
    }

    #[test]
    fn marks_that_keep_a_texture_uncompressed() {
        // Without M4DX_RT_COMPRESS_SELF any mark does; with it only HEAVY. Never compressed before it was seen.
        assert!(compress(SEEN, false) && !compress(SEEN | UAV, false) && !compress(SEEN | FB, false));
        assert!(compress(SEEN | UAV | FB, true) && !compress(SEEN | HEAVY, true) && !compress(UAV, true));
    }

    #[test]
    fn a_frame_is_a_present() {
        // 15 ExecuteCommandLists calls between two presents 20 ms apart: none of them is a frame.
        assert!((0..15).all(|i| !frame_without_present(1000 + i, 1000, 1000)));
        // A long frame isn't an application without presents yet; from NO_PRESENT_MS on, one frame every FRAME_MS.
        assert!(!frame_without_present(1499, 1000, 1000) && frame_without_present(1500, 1000, 1000));
        let (mut last, mut n) = (1500, 0);
        for now in 1500..2500 {
            if frame_without_present(now, 1000, last) {
                (last, n) = (now, n + 1);
            }
        }
        assert_eq!(n, 999 / FRAME_MS);
    }

    fn profile_of(bits: u8, left: u32) -> (Profile, (Key, u32)) {
        let id = (Key { dxgi: 10, w: 1816, h: 1180, array: 1, mips: 1, flags: 3 }, 2);
        let mut p = Profile { path: None, ent: HashMap::new(), left: HashMap::new(), uses: HashMap::new(), ord: HashMap::new(), last_write: std::time::Instant::now() };
        p.ent.insert(id, bits);
        p.left.insert(id, left);
        (p, id)
    }

    #[test]
    fn heavy_by_the_frames_that_use_it() {
        // `n` more frames use the texture, `event(i)` of them (as n frames) need the twin.
        fn run(p: &mut Profile, id: (Key, u32), used: &Arc<AtomicU32>, n: u32, event: impl Fn(u32) -> u32) {
            for i in 0..n {
                used.fetch_add(1, Ordering::Relaxed);
                if event(i) != 0 {
                    p.note_use(id, used, event(i));
                }
            }
        }
        let used = || Arc::new(AtomicU32::new(0));
        // A UAV in every frame (Satisfactory's full-size targets): marked once there are enough, and stays so.
        let ((mut p, id), u) = (profile_of(SEEN | UAV, 0), used());
        run(&mut p, id, &u, AGE_MIN - 1, |_| 1);
        assert!(!p.evaluate() && p.ent[&id] == SEEN | UAV);
        run(&mut p, id, &u, 1, |_| 1);
        assert!(p.evaluate() && (p.ent[&id], p.left[&id]) == (SEEN | UAV | HEAVY, HEAVY_SESSIONS));
        // Any number of frames in a menu that don't use it change nothing.
        assert!(!p.evaluate());
        // Only in the first 30 frames: never marked.
        let ((mut p, id), u) = (profile_of(SEEN, 0), used());
        run(&mut p, id, &u, 30, |_| 1);
        for _ in 0..5000 {
            run(&mut p, id, &u, 1, |_| 0);
            assert!(!p.evaluate());
        }
        // Often at first, then not: marked, then taken back.
        let ((mut p, id), u) = (profile_of(SEEN, 0), used());
        run(&mut p, id, &u, 600, |_| 1);
        assert!(p.evaluate());
        run(&mut p, id, &u, 4200, |_| 0);
        assert!(!p.evaluate());
        run(&mut p, id, &u, 1, |_| 0);
        assert!(p.evaluate() && p.ent[&id] == SEEN);
        // An older session's mark survives that, with the sessions it had left.
        let ((mut p, id), u) = (profile_of(SEEN | HEAVY, 3), used());
        run(&mut p, id, &u, 600, |_| 1);
        assert!(p.evaluate() && p.left[&id] == HEAVY_SESSIONS);
        run(&mut p, id, &u, 9000, |_| 0);
        assert!(p.evaluate() && (p.ent[&id], p.left[&id]) == (SEEN | HEAVY, 3));
        // Uncompressed and checked in one frame of SAMPLE: the same answer as when checked in all, also when the
        // texture is used in every second frame only (frames 0, 2, 4, ...).
        for step in [1, 2] {
            let ((mut p, id), u) = (profile_of(SEEN, 0), used());
            run(&mut p, id, &u, 1600 / step, |i| if i * step % SAMPLE == 0 { SAMPLE } else { 0 });
            assert!(p.uses[&id].events.abs_diff(1600 / step) <= SAMPLE && p.evaluate());
        }
    }

    #[test]
    fn unmarked_targets_are_sampled() {
        // Every draw of a repeating frame is checked within SAMPLE frames, also for a target used in every second frame, and
        // a frame checks no more than one draw in SAMPLE (+ 1).
        for step in [1, 2] {
            for n in [0, 1, 16, 17, 500] {
                assert_eq!((0..SAMPLE).filter(|f| sampled(n, 40 + f * step)).count(), 1);
            }
        }
        assert!((0..100).all(|f| (0..1000).filter(|n| sampled(*n, f)).count() <= 1000 / SAMPLE as usize + 1));
    }

    #[test]
    fn a_hit_makes_every_draw_checked() {
        let new = |marked, checks| Rtc {
            key: Key { dxgi: 10, w: 64, h: 64, array: 1, mips: 1, flags: 3 }, ord: u32::MAX, shape: unsafe { std::mem::zeroed() }, compressed: true, twin: OnceLock::new(),
            noted: AtomicU8::new(0), checks: AtomicU32::new(checks), born: 0, twin_views: Default::default(), frames: Default::default(),
            last_used: AtomicU32::new(0), last_event: AtomicU32::new(0), marked, draws: AtomicU32::new(0),
        };
        // Marked by an earlier session: all. New: the first FEEDBACK_CHECKS, then few, all again after a hit.
        let r = new(true, FEEDBACK_CHECKS);
        assert!((0..10_000).all(|_| r.watch()));
        let r = new(false, 0);
        assert!((0..FEEDBACK_CHECKS).all(|_| r.watch()));
        // (Other tests may advance FRAME meanwhile.)
        assert!((1..=700).contains(&(0..1700).filter(|_| r.watch()).count()));
        r.noted.fetch_or(FB, Ordering::Relaxed);
        assert!((0..10_000).all(|_| r.watch()));
    }

    #[test]
    fn key_round_trip() {
        let k = Key { dxgi: 10, w: 320, h: 200, array: 1, mips: 1, flags: 3 };
        let s = k.fmt();
        assert_eq!(Key::parse(&mut s.split_whitespace()), Some(k));
    }
}
