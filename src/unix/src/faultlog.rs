// SPDX-License-Identifier: LGPL-3.0-or-later
//! What GPU memory existed, and when, for GPU page faults: heaps, buffers and committed textures (created, released by
//! the app, freed) and commits, kept in memory and written to a file at the first GPU error, and at the first stall (the
//! present thread has waited 10 s for a frame's GPU work: a hung GPU may never report an error). macOS's gpuEvent report has
//! the fault address; this says what is, or was, there.
//!
//! On by default: an event is a few atomic stores (a game makes thousands of memory events and tens of thousands of
//! commits per minute), so it barely changes timing, unlike M4DX_PASSLOG, under which a timing-dependent fault may not
//! happen (Returnal under FEX, M2 Pro, 2026-12-23). The same lines go to the pass log when that is on.
//!
//! `M4DX_FAULTLOG`: unset, `~/Library/Caches/M4DX/gpufault/<exe>-<pid>.txt`; `0` off; else the file to write.
//! A stall goes to the same name with `.stall` added, so a GPU error after it still gets its own file.
//!
//! File: `<seconds since the first event> <event> ...`, oldest first, addresses and sizes in hex:
//! `Ha <address> <size> <kind>` / `Hr <address>` / `Hf <address> <size>`: a heap, or a committed buffer's own;
//! `Ba` / `Br` / `Bf`: a buffer (`Br` alone: a placed one, or a committed one whose heap follows as `Hf`);
//! `Ta <id> <size>` / `Tr` / `Tf`: a committed texture (Metal gives it no address: its resource ID);
//! `Pr <pipeline> <queues> <0 graphics, 1 compute>`: a pipeline the app released while that many queues had work running
//! (freed once they are past it; an identifier, not a GPU address);
//! `Cm <queue> <value> <command buffers>`: a commit; `!E <queue> <value> <code>`: the failed one;
//! `!H <queue> <reached> <wanted>`: a stall: every commit of the queue up to value `reached` has completed, and the frame
//! waits for `wanted`.
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::OnceLock;
use std::time::Instant;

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
}
const TAGS: [&str; 13] = ["Ha", "Hr", "Hf", "Ba", "Br", "Bf", "Ta", "Tr", "Tf", "Pr", "Cm", "!E", "!H"];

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

fn on() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| !std::env::var("M4DX_FAULTLOG").is_ok_and(|v| v.trim() == "0"))
}

fn start() -> Instant {
    static T: OnceLock<Instant> = OnceLock::new();
    *T.get_or_init(Instant::now)
}

fn text(e: u64, a: u64, b: u64, c: u64) -> String {
    let tag = TAGS.get(e as usize).copied().unwrap_or("?");
    if e == Ev::Commit as u64 || e == Ev::Error as u64 || e == Ev::Stall as u64 {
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

/// A commit failed: writes the file, at the first error of the process.
pub fn error(queue: u64, value: u64, code: u64) {
    rec(Ev::Error, queue, value, code);
    static DONE: AtomicBool = AtomicBool::new(false);
    if on() && !DONE.swap(true, Relaxed) {
        save("");
    }
}

/// A frame's GPU work has not completed for 10 s: writes the file, at the first stall of the process.
pub fn stall(queue: u64, reached: u64, wanted: u64) {
    rec(Ev::Stall, queue, reached, wanted);
    static DONE: AtomicBool = AtomicBool::new(false);
    if on() && !DONE.swap(true, Relaxed) {
        save(".stall");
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
    match std::fs::File::create(&path).and_then(|f| write(std::io::BufWriter::new(f))) {
        Ok(()) => eprintln!("m4dx: GPU memory history written to {}", path.display()),
        Err(e) => eprintln!("m4dx: GPU memory history: {}: {e}", path.display()),
    }
}

fn write(mut w: impl Write) -> std::io::Result<()> {
    let mut v = Vec::new();
    let (lm, lc) = (MEMORY.read(&mut v), COMMITS.read(&mut v));
    v.sort_unstable();
    let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    writeln!(w, "# M4DX GPU memory history v1 (src/unix/src/faultlog.rs); written at {:.6} = unix time {unix:.3}", start().elapsed().as_secs_f64())?;
    writeln!(w, "# older events lost: {lm} memory, {lc} commits")?;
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

    #[test]
    fn lines() {
        assert_eq!(text(Ev::HeapFree as u64, 0x11e18e0000, 0x20000, 0), "Hf 11e18e0000 20000 0");
        assert_eq!(text(Ev::PsoRelease as u64, 0xab, 2, 1), "Pr ab 2 1");
        assert_eq!(text(Ev::Commit as u64, 0xab, 11288, 1), "Cm ab 11288 1");
        assert_eq!(text(Ev::Stall as u64, 0xab, 11288, 11290), "!H ab 11288 11290");
    }
}
