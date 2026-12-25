// SPDX-License-Identifier: LGPL-3.0-or-later
//! What GPU memory existed, and when, for GPU page faults: heaps, buffers and committed textures (created, released by
//! the app, freed), commits, and what the last command buffers contain (passes, pipelines, dispatches), kept in memory and
//! written to a file at the first GPU error, and at the first stalls (the present thread has waited 3 s for a frame's GPU
//! work: macOS resets a hung GPU after about 5 s, or the whole machine goes down with it). macOS's gpuEvent report has
//! the fault address; this says what is, or was, there. tools/faultlog.py lists the unfinished commits and their passes.
//!
//! On by default: an event is a few atomic stores, and a draw that keeps the pipeline only a comparison, so it barely
//! changes timing, unlike M4DX_PASSLOG, under which a timing-dependent fault may not
//! happen (Returnal under FEX, M2 Pro, 2026-12-23). The same lines go to the pass log when that is on.
//!
//! `M4DX_FAULTLOG`: unset, `~/Library/Caches/M4DX/gpufault/<exe>-<pid>.txt`; `0` off; else the file to write.
//! A stall goes to the same name with `.stall` added (`.stall2`, `.stall3` for the next two: a slow load can stall
//! too), so a GPU error after it still gets its own file.
//!
//! File: `<seconds since the first event> <event> ...`, oldest first, addresses and sizes in hex:
//! `Ha <address> <size> <kind>` / `Hr <address>` / `Hf <address> <size>`: a heap, or a committed buffer's own;
//! `Ba` / `Br` / `Bf`: a buffer (`Br` alone: a placed one, or a committed one whose heap follows as `Hf`);
//! `Ta <id> <size>` / `Tr` / `Tf`: a committed texture (Metal gives it no address: its resource ID);
//! `Pz <pipeline> <queues> <0 graphics, 1 compute>`: a pipeline the app released while that many queues had work running
//! (freed once they are past it; an identifier, not a GPU address);
//! `Cm <queue> <value> <command buffers>`: a commit; `!E <queue> <value> <code>`: the failed one;
//! `!H <queue> <reached> <wanted>`: a stall: every commit of the queue up to value `reached` has completed, and the frame
//! waits for `wanted`.
//! The first `!E` of a queue is not proof that this commit hung: Metal holds back the feedback of finished commits behind
//! a queue wait, and reports them as failed too when the GPU is reset (Returnal, M2 Pro, 2026-12-24: 11 finished commits).
//! `!H` counts GPU-signalled values, and a frame's present is committed only after the frame's work has finished.
//! Command buffers, by address (Metal reuses them: a `Cb` line owns the lines of its buffer back to the last `Pb`):
//! `Pb <cb>`: encoding starts; `Cb <cb> <queue> <value>`: committed, as part of that `Cm`;
//! `Pr <cb> <width>x<height> <kind> c<colour MTLPixelFormat> d<depth MTLPixelFormat>`: a render pass (attachment 0's
//! format, 0 none), kind `draw`, `clear`, `resolve` or `present`; `Pg <cb> <vs> <ps>`: its draws from here on use another
//! pipeline (the M4DX_SHADER_DUMP names); `Pd <cb> <hash> <thread groups>`: a dispatch (0 groups: indirect).
//! A `Pg` has the time of its pass, not its own.
use std::cell::Cell;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::OnceLock;
use std::time::Instant;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u64)]
pub enum Ev {
    HeapNew,
    HeapRelease,
    HeapFree,
    BufNew,
    BufRelease,
    BufFree,
    TexNew,
    TexRelease,
    TexFree,
    PsoRelease,
    Commit,
    Error,
    Stall,
    CbBegin,
    Pass,
    Pipeline,
    Dispatch,
    CbCommit,
}
const TAGS: [&str; 18] = ["Ha", "Hr", "Hf", "Ba", "Br", "Bf", "Ta", "Tr", "Tf", "Pz", "Cm", "!E", "!H", "Pb", "Pr", "Pg", "Pd", "Cb"];

/// What a render pass is for (`pass`).
#[derive(Clone, Copy)]
pub enum Kind {
    Draw,
    Clear,
    Resolve,
    Present,
}
const KINDS: [&str; 4] = ["draw", "clear", "resolve", "present"];

struct Slot {
    /// Position in the event order + 1; 0 while empty or being written.
    seq: AtomicU64,
    v: [AtomicU64; 5], // time (ns), event, a, b, c
}

struct Ring<const N: usize> {
    next: AtomicU64,
    slots: [Slot; N],
}

impl<const N: usize> Ring<N> {
    const fn new() -> Self {
        Ring { next: AtomicU64::new(0), slots: [const { Slot { seq: AtomicU64::new(0), v: [const { AtomicU64::new(0) }; 5] } }; N] }
    }

    fn push(&self, v: [u64; 5]) {
        let n = self.next.fetch_add(1, Relaxed);
        let s = &self.slots[n as usize % N];
        s.seq.store(0, Relaxed);
        std::sync::atomic::fence(Release);
        for (d, x) in s.v.iter().zip(v) {
            d.store(x, Relaxed);
        }
        s.seq.store(n + 1, Release);
    }

    /// The complete entries (one being overwritten meanwhile is skipped), and how many were lost to newer ones.
    fn read(&self, out: &mut Vec<[u64; 5]>) -> u64 {
        for s in &self.slots {
            let q = s.seq.load(Acquire);
            let v = std::array::from_fn(|i| s.v[i].load(Relaxed));
            std::sync::atomic::fence(Acquire);
            if q != 0 && s.seq.load(Relaxed) == q {
                out.push(v);
            }
        }
        self.next.load(Relaxed).saturating_sub(N as u64)
    }
}

/// Apart, so that commits don't push out the older memory events.
static MEMORY: Ring<65536> = Ring::new();
static COMMITS: Ring<8192> = Ring::new();
/// What command buffers contain: the last few dozen frames at least.
static PASSES: Ring<65536> = Ring::new();

pub fn on() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| !std::env::var("M4DX_FAULTLOG").is_ok_and(|v| v.trim() == "0"))
}

fn start() -> Instant {
    static T: OnceLock<Instant> = OnceLock::new();
    *T.get_or_init(Instant::now)
}

fn text(e: u64, a: u64, b: u64, c: u64) -> String {
    let tag = TAGS.get(e as usize).copied().unwrap_or("?");
    if e == Ev::CbBegin as u64 {
        format!("{tag} {a:x}")
    } else if e == Ev::Pass as u64 {
        let kind = KINDS.get((c >> 32) as usize).copied().unwrap_or("?");
        format!("{tag} {a:x} {}x{} {kind} c{} d{}", b >> 32, b as u32, c as u16, (c >> 16) as u16)
    } else if e == Ev::Pipeline as u64 {
        format!("{tag} {a:x} {b:016x} {c:016x}")
    } else if e == Ev::Dispatch as u64 {
        format!("{tag} {a:x} {b:016x} {c}")
    } else if e == Ev::CbCommit as u64 {
        format!("{tag} {a:x} {b:x} {c}")
    } else if [Ev::Commit, Ev::Error, Ev::Stall].iter().any(|x| *x as u64 == e) {
        format!("{tag} {a:x} {b} {c}")
    } else {
        format!("{tag} {a:x} {b:x} {c}")
    }
}

pub fn rec(e: Ev, a: u64, b: u64, c: u64) {
    if on() {
        let v = [start().elapsed().as_nanos() as u64, e as u64, a, b, c];
        if matches!(e, Ev::Commit | Ev::Error | Ev::Stall) { COMMITS.push(v) } else { MEMORY.push(v) }
    }
    // The pass log has its own `!E` line, with the frame tag.
    if e != Ev::Error {
        crate::passlog::line(|| text(e as u64, a, b, c));
    }
}

type Cb = ProtocolObject<dyn MTL4CommandBuffer>;

fn addr(cb: &Cb) -> u64 {
    cb as *const Cb as *const u8 as u64
}

thread_local! {
    /// The command buffer, time and pipeline of this thread's last pass event: a draw then needs no clock.
    static LAST: Cell<(u64, u64, [u64; 2])> = const { Cell::new((0, 0, [0; 2])) };
}

fn now() -> u64 {
    start().elapsed().as_nanos() as u64
}

pub fn cb_begin(cb: &Cb) {
    if on() {
        PASSES.push([now(), Ev::CbBegin as u64, addr(cb), 0, 0]);
    }
}

/// After a commit (`rec(Ev::Commit)`): each of its command buffers.
pub fn cb_commit(cb: &Cb, queue: u64, value: u64) {
    if on() {
        PASSES.push([now(), Ev::CbCommit as u64, addr(cb), queue, value]);
    }
}

/// A render pass opens in `cb`.
pub fn pass(cb: &Cb, rp: &MTL4RenderPassDescriptor, kind: Kind) {
    if !on() {
        return;
    }
    let (ca, da) = (unsafe { rp.colorAttachments().objectAtIndexedSubscript(0) }, rp.depthAttachment());
    let (ct, dt) = (ca.texture(), da.texture());
    let fmt = |t: &Option<Retained<ProtocolObject<dyn MTLTexture>>>| t.as_ref().map_or(0, |t| t.pixelFormat().0 as u64 & 0xffff);
    // The size of the attachments' mip level, where the pass doesn't set its own.
    let (mut w, mut h) = (rp.renderTargetWidth() as u64, rp.renderTargetHeight() as u64);
    if w == 0 || h == 0 {
        if let Some((t, level)) = ct.as_ref().map(|t| (t, ca.level())).or(dt.as_ref().map(|t| (t, da.level()))) {
            (w, h) = ((t.width() as u64 >> level).max(1), (t.height() as u64 >> level).max(1));
        }
    }
    let (cb, t) = (addr(cb), now());
    LAST.set((cb, t, [0; 2]));
    PASSES.push([t, Ev::Pass as u64, cb, w << 32 | h & 0xffff_ffff, fmt(&ct) | fmt(&dt) << 16 | (kind as u64) << 32]);
}

/// This thread continues a pass that may have been opened on another one.
pub fn pass_continues() {
    LAST.set((0, 0, [0; 2]));
}

/// A draw with these shaders: recorded when they differ from the previous draw's in the pass.
pub fn draw(cb: &Cb, hashes: [u64; 2]) {
    if !on() {
        return;
    }
    let (last, mut t, h) = LAST.get();
    let cb = addr(cb);
    if last == cb && h == hashes {
        return;
    }
    if last != cb {
        t = now();
    }
    // One later than the last event, so that sorting by time keeps the order.
    t += 1;
    LAST.set((cb, t, hashes));
    PASSES.push([t, Ev::Pipeline as u64, cb, hashes[0], hashes[1]]);
}

pub fn dispatch(cb: &Cb, hash: u64, groups: u64) {
    if on() {
        PASSES.push([now(), Ev::Dispatch as u64, addr(cb), hash, groups]);
    }
}

/// A commit failed: writes the file, at the first error of the process.
pub fn error(queue: u64, value: u64, code: u64) {
    rec(Ev::Error, queue, value, code);
    static DONE: AtomicBool = AtomicBool::new(false);
    if on() && !DONE.swap(true, Relaxed) {
        save("");
    }
}

/// A frame's GPU work has not completed for 3 s: writes a file, at the first three stalls of the process.
pub fn stall(queue: u64, reached: u64, wanted: u64) {
    rec(Ev::Stall, queue, reached, wanted);
    static COUNT: AtomicU64 = AtomicU64::new(0);
    if on() {
        match COUNT.fetch_add(1, Relaxed) {
            0 => save(".stall"),
            n @ 1..=2 => save(&format!(".stall{}", n + 1)),
            _ => {}
        }
    }
}

fn save(suffix: &str) {
    let mut path = match std::env::var_os("M4DX_FAULTLOG").filter(|p| !p.is_empty()) {
        Some(p) => std::path::PathBuf::from(p),
        None => {
            let Some(home) = std::env::var_os("HOME") else { return };
            std::path::PathBuf::from(home).join("Library/Caches/M4DX/gpufault").join(format!("{}-{}.txt", crate::rtc::exe_name(), std::process::id()))
        }
    };
    path.as_mut_os_string().push(suffix);
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    // Synced to the disk: the machine may go down with the GPU.
    match std::fs::File::create(&path).and_then(|f| write(std::io::BufWriter::new(&f)).and_then(|()| f.sync_all())) {
        Ok(()) => eprintln!("m4dx: GPU memory history written to {}", path.display()),
        Err(e) => eprintln!("m4dx: GPU memory history: {}: {e}", path.display()),
    }
}

fn write(mut w: impl Write) -> std::io::Result<()> {
    let mut v = Vec::new();
    let (lm, lc, lp) = (MEMORY.read(&mut v), COMMITS.read(&mut v), PASSES.read(&mut v));
    v.sort_unstable();
    let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    writeln!(w, "# M4DX GPU memory history v2 (src/unix/src/faultlog.rs); written at {:.6} = unix time {unix:.3}", start().elapsed().as_secs_f64())?;
    writeln!(w, "# older events lost: {lm} memory, {lc} commits, {lp} passes")?;
    for [t, e, a, b, c] in v {
        writeln!(w, "{:.6} {}", t as f64 / 1e9, text(e, a, b, c))?;
    }
    w.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_keeps_the_newest() {
        static R: Ring<8> = Ring::new();
        for i in 0..20u64 {
            R.push([i, Ev::HeapNew as u64, i, 0, 0]);
        }
        let mut v = Vec::new();
        assert_eq!(R.read(&mut v), 12);
        v.sort_unstable();
        assert_eq!(v.iter().map(|e| e[0]).collect::<Vec<_>>(), (12..20).collect::<Vec<_>>());
    }

    /// Read while a writer runs: no entry mixes two events. (Two writers could only meet in one slot when one stalls
    /// for a whole lap of the ring; such an entry would be garbage, not a crash.)
    #[test]
    fn ring_entries_are_whole() {
        static R: Ring<64> = Ring::new();
        std::thread::scope(|s| {
            s.spawn(|| (0..200_000u64).for_each(|i| R.push([i; 5])));
            for _ in 0..200 {
                let mut v = Vec::new();
                R.read(&mut v);
                assert!(v.iter().all(|e| e.iter().all(|x| *x == e[0])));
            }
        });
    }

    #[test]
    fn file() {
        rec(Ev::HeapNew, 0xabc0000, 0x10000, 0);
        rec(Ev::HeapFree, 0xabc0000, 0x10000, 0);
        rec(Ev::Error, 0xf00, 7, 1);
        let mut out = Vec::new();
        write(&mut out).unwrap();
        let s = String::from_utf8(out).unwrap();
        let at = |x: &str| s.find(x).unwrap_or_else(|| panic!("{x} missing"));
        assert!(s.starts_with("# M4DX GPU memory history"));
        assert!(at(" Ha abc0000 10000 0") < at(" Hf abc0000 10000 0") && at(" Hf abc0000") < at(" !E f00 7 1"));
    }

    /// Real Metal objects: a command buffer's lines, in order, under one address, up to its commit.
    #[test]
    fn command_buffer() {
        let Some(dev) = MTLCreateSystemDefaultDevice() else { return };
        let (Some(alloc), Some(cb)) = (dev.newCommandAllocator(), dev.newCommandBuffer()) else { return };
        let td = unsafe { MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(MTLPixelFormat::RGBA16Float, 64, 32, true) };
        td.setUsage(MTLTextureUsage::RenderTarget);
        td.setStorageMode(MTLStorageMode::Private);
        let tex = dev.newTextureWithDescriptor(&td).unwrap();
        cb.beginCommandBufferWithAllocator(&alloc);
        cb_begin(&cb);
        let rp = MTL4RenderPassDescriptor::new();
        let att = unsafe { rp.colorAttachments().objectAtIndexedSubscript(0) };
        att.setTexture(Some(&tex));
        att.setLevel(1);
        pass(&cb, &rp, Kind::Draw);
        draw(&cb, [1, 2]);
        draw(&cb, [1, 2]);
        draw(&cb, [1, 3]);
        dispatch(&cb, 4, 5);
        cb.endCommandBuffer();
        cb_commit(&cb, 0xaa, 9);
        let mut out = Vec::new();
        write(&mut out).unwrap();
        let a = format!("{:x}", addr(&cb));
        let s = String::from_utf8(out).unwrap();
        let got: Vec<String> = s.lines().filter_map(|l| l.split_once(' ')).filter(|(_, l)| l.split(' ').nth(1) == Some(&*a)).map(|(_, l)| l.replace(&a, "@")).collect();
        let want = ["Pb @", "Pr @ 32x16 draw c115 d0", "Pg @ 0000000000000001 0000000000000002", "Pg @ 0000000000000001 0000000000000003", "Pd @ 0000000000000004 5", "Cb @ aa 9"];
        assert_eq!(got, want);
    }

    #[test]
    fn lines() {
        assert_eq!(text(Ev::HeapFree as u64, 0x11e18e0000, 0x20000, 0), "Hf 11e18e0000 20000 0");
        assert_eq!(text(Ev::PsoRelease as u64, 0xab, 2, 1), "Pz ab 2 1");
        assert_eq!(text(Ev::Commit as u64, 0xab, 11288, 1), "Cm ab 11288 1");
        assert_eq!(text(Ev::Stall as u64, 0xab, 11288, 11290), "!H ab 11288 11290");
        assert_eq!(text(Ev::CbBegin as u64, 0xcb, 0, 0), "Pb cb");
        assert_eq!(text(Ev::Pass as u64, 0xcb, 512 << 32 | 256, 115 | 252 << 16 | (Kind::Clear as u64) << 32), "Pr cb 512x256 clear c115 d252");
        assert_eq!(text(Ev::Pipeline as u64, 0xcb, 0x1f, 0xcbf29ce484222325), "Pg cb 000000000000001f cbf29ce484222325");
        assert_eq!(text(Ev::Dispatch as u64, 0xcb, 0xd9, 4080), "Pd cb 00000000000000d9 4080");
        assert_eq!(text(Ev::CbCommit as u64, 0xcb, 0xab, 11288), "Cb cb ab 11288");
    }
}
