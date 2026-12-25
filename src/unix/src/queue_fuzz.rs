// SPDX-License-Identifier: LGPL-3.0-or-later
//! Random and hand-made programs over several queues: Waits, Signals, copies, CPU Signals, blocked CPU threads, fence releases.
//! `check` says, without M4DX, whether D3D12 lets a program finish; only such programs run. Then every round must finish
//! without a stall (Metal drops a queue wait after ~4 s, so a stall also lets work run before its Wait), and every copy
//! must have read what its Waits promise. research/queue_stall.md.
//! The fence calls are legal D3D12. The copies are not strictly: they go through M4DX's unix calls, from one buffer to itself (a readback
//! heap), which several queues write at once in different places. tests/sync/waitorder.cpp shows the same faults in plain, legal D3D12.
//!
//! All tests are ignored (they need a GPU of their own):
//! `cargo test --release --lib queue_fuzz -- --ignored --nocapture --test-threads=1`
//! QF_ROUNDS, QF_SEED, QF_ONLY=<round,...>: which random rounds. QF_CALLS=serial: one thread calls for all queues (default: one
//! thread per queue). QF_NOMIX=1: no CPU Signals on the fence the queues share. QF_FILE: programs to run instead, one per
//! line (`Prog::parse`), QF_REPEAT times each. QF_STOP=1: end at the first stall. QF_PRINT=1: print failed programs.
//! QF_SHOW=1: only print the programs of QF_ONLY. QF_TRACE=1: also what went onto the Metal queues.
use super::*;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::*};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    Wait(usize, u64),
    Signal(usize, u64),
    /// Cell of the upload (true) or the result buffer, to a cell of the result buffer.
    Copy(bool, u64, u64),
    Drain,
    Sleep(u64),
    /// The CPU writes the upload cell.
    Fill(u64),
    /// ID3D12Fence::SetEventOnCompletion and a wait for it.
    Block(usize, u64),
    Release(usize),
}

/// The CPU thread's number among the actors; the queues are 0..CPU.
const CPU: usize = 3;
const CELL: u64 = 256 << 10;
const CELLS: u64 = 64;

/// Operations with who calls them, in an order in which they could run one after the other.
#[derive(Clone, Debug, Default)]
struct Prog(Vec<(usize, Op)>);

impl Prog {
    /// `<queue or c>w<fence>:<value>` Wait, `s` Signal, `u<src>:<dst>` copy from upload, `m<src>:<dst>` from results, `d` drain,
    /// `z<us>` sleep, `f<cell>` fill, `b<fence>:<value>` block, `r<fence>` release.
    fn parse(s: &str) -> Prog {
        Prog(s.split_whitespace().map(|t| {
            let who = if t.starts_with('c') { CPU } else { t[..1].parse().unwrap() };
            let mut n = t[2..].split(':').map(|x| x.parse::<u64>().unwrap_or(0));
            let (a, b) = (n.next().unwrap_or(0), n.next().unwrap_or(0));
            (who, match &t[1..2] {
                "w" => Op::Wait(a as usize, b),
                "s" => Op::Signal(a as usize, b),
                "u" => Op::Copy(true, a, b),
                "m" => Op::Copy(false, a, b),
                "d" => Op::Drain,
                "z" => Op::Sleep(a),
                "f" => Op::Fill(a),
                "b" => Op::Block(a as usize, b),
                "r" => Op::Release(a as usize),
                x => panic!("{x}"),
            })
        }).collect())
    }

    fn print(&self) -> String {
        self.0.iter().map(|&(q, op)| {
            let q = if q == CPU { "c".into() } else { q.to_string() };
            match op {
                Op::Wait(f, v) => format!("{q}w{f}:{v}"),
                Op::Signal(f, v) => format!("{q}s{f}:{v}"),
                Op::Copy(u, a, b) => format!("{q}{}{a}:{b}", if u { "u" } else { "m" }),
                Op::Drain => format!("{q}d"),
                Op::Sleep(t) => format!("{q}z{t}"),
                Op::Fill(k) => format!("{q}f{k}"),
                Op::Block(f, v) => format!("{q}b{f}:{v}"),
                Op::Release(f) => format!("{q}r{f}"),
            }
        }).collect::<Vec<_>>().join(" ")
    }

    fn fences(&self) -> usize {
        self.0.iter().map(|&(_, op)| match op { Op::Wait(f, _) | Op::Signal(f, _) | Op::Block(f, _) | Op::Release(f) => f + 1, _ => 0 }).max().unwrap_or(0)
    }

    /// Whether D3D12 defines the program and it must finish, whatever the timing. Built from what must come before what:
    /// each operation has a call (in its thread's order) and, for a queue's, a run (in its queue's order, after the call).
    /// `serial`: one thread calls for all queues. A drain counts as blocking until the queue has run everything before it,
    /// more than M4DX or D3D12 ask for.
    /// - Every fence's Signals come one after the other, with rising values: so a Wait for v ends with the first Signal
    ///   of v or more, and there is no other order the values could take.
    /// - Every Wait and Block has such a Signal, or the fence's release, which comes after the Wait's call.
    /// - Nothing comes before itself (no deadlock).
    /// - A cell is written once, before each read of it.
    fn check(&self, serial: bool) -> Result<(), String> {
        let n = self.0.len();
        // Nodes: i = call, n + i = run (CPU operations: the same moment, only the call is used).
        let run = |i: usize| if self.0[i].0 == CPU { i } else { n + i };
        let mut after: Vec<Vec<usize>> = vec![vec![]; 2 * n]; // after[x]: what x must come after
        let mut last_call = [None; 2 * CPU + 2];
        let mut last_run = [None; CPU];
        for (i, &(q, op)) in self.0.iter().enumerate() {
            let thread = if q == CPU { CPU } else if serial { 0 } else { q };
            after[i].extend(last_call[thread].replace(i));
            if q != CPU {
                after[n + i].push(i);
                after[n + i].extend(last_run[q].replace(n + i));
                if op == Op::Drain {
                    // The next call of the thread waits for the queue: the drain's call is over once it ran.
                    last_call[thread] = Some(n + i);
                }
            }
        }
        let mut signals: Vec<Vec<(u64, usize)>> = vec![vec![]; self.fences()];
        let mut release = vec![None; self.fences()];
        for (i, &(_, op)) in self.0.iter().enumerate() {
            match op {
                Op::Signal(f, v) => signals[f].push((v, run(i))),
                Op::Release(f) => release[f] = Some(run(i)),
                _ => {}
            }
        }
        for s in &mut signals {
            s.sort();
        }
        let mut wrote = std::collections::HashMap::new();
        for (i, &(_, op)) in self.0.iter().enumerate() {
            let cell = match op { Op::Copy(_, _, k) => (false, k), Op::Fill(k) => (true, k), _ => continue };
            if wrote.insert(cell, run(i)).is_some() {
                return Err(format!("cell {cell:?} written twice"));
            }
        }
        for (i, &(_, op)) in self.0.iter().enumerate() {
            let (Op::Wait(f, v) | Op::Block(f, v)) = op else { continue };
            if v == 0 {
                continue;
            }
            if let Some(r) = release[f] {
                if !signals[f].is_empty() || !matches!(op, Op::Wait(..)) {
                    return Err(format!("fence {f}: released, but more than waited on"));
                }
                after[r].push(i);
                after[run(i)].push(r);
            } else {
                let Some(&(_, s)) = signals[f].iter().find(|s| s.0 >= v) else { return Err(format!("nobody signals fence {f} to {v}")) };
                after[run(i)].push(s);
            }
        }
        // before[x]: everything that comes before x. Repeated until nothing changes; a node before itself is a deadlock.
        let mut left: Vec<usize> = after.iter().map(Vec::len).collect();
        let mut next: Vec<Vec<usize>> = vec![vec![]; 2 * n];
        for (x, a) in after.iter().enumerate() {
            a.iter().for_each(|&y| next[y].push(x));
        }
        let words = (2 * n).div_ceil(64);
        let mut before = vec![vec![0u64; words]; 2 * n];
        let mut ready: Vec<usize> = (0..2 * n).filter(|&x| left[x] == 0).collect();
        let mut seen = 0;
        while let Some(x) = ready.pop() {
            seen += 1;
            let mut b = before[x].clone();
            b[x / 64] |= 1 << (x % 64);
            for &y in &next[x] {
                before[y].iter_mut().zip(&b).for_each(|(a, b)| *a |= b);
                left[y] -= 1;
                if left[y] == 0 {
                    ready.push(y);
                }
            }
        }
        if seen < 2 * n {
            return Err("deadlock".into());
        }
        let is_before = |a: usize, b: usize| before[b][a / 64] >> (a % 64) & 1 == 1;
        for (f, s) in signals.iter().enumerate() {
            for w in s.windows(2) {
                if w[0].0 == w[1].0 || !is_before(w[0].1, w[1].1) {
                    return Err(format!("fence {f}: Signals {} and {} in no fixed order", w[0].0, w[1].0));
                }
            }
        }
        for (i, &(_, op)) in self.0.iter().enumerate() {
            if let Op::Copy(up, s, _) = op {
                if !wrote.get(&(up, s)).is_some_and(|&w| is_before(w, run(i))) {
                    return Err(format!("cell {s} read before it is written"));
                }
            }
        }
        Ok(())
    }

    /// What each result cell holds in the end.
    fn expect(&self, r: u64) -> Vec<(u64, u64)> {
        let mut cells = std::collections::HashMap::new();
        for &(_, op) in &self.0 {
            match op {
                Op::Fill(k) => { cells.insert((true, k), token(r, k)); }
                Op::Copy(up, s, k) => { let t = cells[&(up, s)]; cells.insert((false, k), t); }
                _ => {}
            }
        }
        cells.into_iter().filter(|(k, _)| !k.0).map(|(k, t)| (k.1, t)).collect()
    }
}

fn token(r: u64, k: u64) -> u64 {
    (r << 32) | (k << 8) | 7
}

struct Rng(u64);
impl Rng {
    fn n(&mut self, m: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % m
    }
}

/// Fences 0-2: one per queue; 3: signalled by the CPU; 4: by every queue and (`mix`) the CPU; 5..: released, never signalled.
fn random(seed: u64, round: u64, mix: bool) -> Prog {
    let mut g = Rng((seed * 1_000_003 + round + 1).wrapping_mul(0x9E3779B97F4A7C15) | 1);
    let mut p: Vec<(usize, Op)> = vec![];
    let mut at: Vec<usize> = vec![];
    let (mut c, mut m, mut x) = (0, 0, 5);
    for k in 0..CELLS {
        let q = g.n(CPU as u64) as usize;
        if g.n(8) == 0 {
            p.push((q, Op::Sleep(g.n(400))));
        }
        if g.n(10) == 0 {
            p.push((q, Op::Wait(x, 1 + g.n(9))));
            p.push((CPU, Op::Sleep(g.n(1500))));
            p.push((CPU, Op::Release(x)));
            x += 1;
        }
        let multi = g.n(5) == 0;
        if multi {
            p.push((q, Op::Wait(4, m)));
        }
        if k == 0 || g.n(5) < 2 {
            c += 1;
            p.push((CPU, Op::Sleep(if g.n(20) == 0 { 8000 } else { g.n(700) })));
            p.push((CPU, Op::Fill(k)));
            p.push((CPU, Op::Signal(3, c)));
            p.push((q, Op::Wait(3, c)));
            p.push((q, Op::Copy(true, k, k)));
        } else {
            let s = g.n(k.min(12)) + k - k.min(12);
            let sq = at[s as usize];
            // Any value above the signal before it means the same Signal.
            let prev = (0..s).rev().find(|&i| at[i as usize] == sq).map_or(0, |i| i + 1);
            if sq != q || g.n(3) == 0 {
                p.push((q, Op::Wait(sq, prev + 1 + g.n(s + 1 - prev))));
            }
            p.push((q, Op::Copy(false, s, k)));
        }
        at.push(q);
        if multi {
            m += 1;
            p.push((q, Op::Signal(4, m)));
        }
        p.push((q, Op::Signal(q, k + 1)));
        if g.n(9) == 0 {
            p.push((q, Op::Drain));
        }
        if g.n(12) == 0 && mix {
            p.push((CPU, Op::Block(4, m)));
            m += 1;
            p.push((CPU, Op::Signal(4, m)));
        }
    }
    Prog(p)
}

fn q_signal(q: u64, f: u64, v: u64) {
    let mut p = wire::m4dx_queue_fence_params { queue: q, fence: f, value: v };
    assert_eq!(unsafe { queue_signal(&mut p as *mut _ as *mut c_void) }, 0);
}

fn q_wait(q: u64, f: u64, v: u64) {
    let mut p = wire::m4dx_queue_fence_params { queue: q, fence: f, value: v };
    assert_eq!(unsafe { queue_wait(&mut p as *mut _ as *mut c_void) }, 0);
}

fn block(f: u64, v: u64) {
    let mut p = wire::m4dx_fence_wait_params { fence: f, value: v, timeout_ms: u32::MAX, reached: 0 };
    unsafe { fence_wait(&mut p as *mut _ as *mut c_void) };
}

/// The device, queues and memory all rounds use; never freed, so work that runs early reads old data, not freed memory.
struct Rig {
    dev: u64,
    qs: Vec<u64>,
    up: (u64, u64),
    mid: (u64, u64),
}

impl Rig {
    fn new() -> Rig {
        let mut d = wire::m4dx_device_create_params::default();
        assert_eq!(unsafe { device_create(&mut d as *mut _ as *mut c_void) }, 0);
        let dev = d.device;
        let buf = || {
            let mut p = wire::m4dx_buffer_create_params { device: dev, size: CELL * CELLS, heap: wire::M4DX_HEAP_READBACK, ..Default::default() };
            assert_eq!(unsafe { buffer_create(&mut p as *mut _ as *mut c_void) }, 0);
            (p.buffer, p.cpu_ptr)
        };
        let (up, mid) = (buf(), buf());
        let qs = (0..CPU).map(|_| {
            let mut p = wire::m4dx_queue_create_params { device: dev, ..Default::default() };
            unsafe { queue_create(&mut p as *mut _ as *mut c_void) };
            p.queue
        }).collect();
        Rig { dev, qs, up, mid }
    }

    fn copy(&self, h: u64, up: bool, s: u64, k: u64) {
        let mut c = wire::m4dx_cmd_copy_buffer::default();
        c.h = wire::m4dx_cmd_header { op: wire::M4DX_OP_COPY_BUFFER as _, flags: 0, size: size_of::<wire::m4dx_cmd_copy_buffer>() as _ };
        (c.dst, c.dst_offset, c.src, c.src_offset, c.size) = (self.mid.0, k * CELL, if up { self.up.0 } else { self.mid.0 }, s * CELL, CELL);
        let l = wire::m4dx_cmd_list { data: &c as *const _ as u64, size: size_of_val(&c) as u64, enc: 0 };
        let mut p = wire::m4dx_queue_submit_params { queue: h, lists: &l as *const _ as u64, count: 1, ..Default::default() };
        assert_eq!(unsafe { queue_submit(&mut p as *mut _ as *mut c_void) }, 0);
    }

    /// Runs the program. How long it took, and how many copies read something else than they should.
    fn run(&self, prog: &Prog, r: u64, serial: bool) -> (Duration, usize) {
        let fs: Vec<u64> = (0..prog.fences()).map(|_| {
            let mut p = wire::m4dx_fence_create_params { device: self.dev, ..Default::default() };
            unsafe { fence_create(&mut p as *mut _ as *mut c_void) };
            p.fence
        }).collect();
        unsafe {
            std::ptr::write_bytes(self.up.1 as *mut u8, 0xEE, (CELL * CELLS) as usize);
            std::ptr::write_bytes(self.mid.1 as *mut u8, 0xDD, (CELL * CELLS) as usize);
        }
        // Waits called per fence: a release comes after them (the app must not use a fence it released).
        let called: Vec<AtomicUsize> = fs.iter().map(|_| AtomicUsize::new(0)).collect();
        let waits = |f: usize| prog.0.iter().filter(|x| matches!(x.1, Op::Wait(g, _) if g == f)).count();
        let done = AtomicBool::new(false);
        let left = [const { AtomicUsize::new(0) }; CPU + 1];
        let step = |q: usize, op: Op| match op {
            Op::Wait(f, v) => {
                q_wait(self.qs[q], fs[f], v);
                called[f].fetch_add(1, SeqCst);
            }
            Op::Signal(f, v) => {
                std::sync::atomic::fence(SeqCst);
                q_signal(if q == CPU { 0 } else { self.qs[q] }, fs[f], v);
            }
            Op::Copy(up, s, k) => self.copy(self.qs[q], up, s, k),
            Op::Drain => unsafe { handles::queue(self.qs[q]) }.unwrap().drain(),
            Op::Sleep(us) => std::thread::sleep(Duration::from_micros(us)),
            Op::Fill(k) => unsafe {
                ((self.up.1 + k * CELL) as *mut u64).write_volatile(token(r, k));
                ((self.up.1 + (k + 1) * CELL - 8) as *mut u64).write_volatile(token(r, k));
            },
            Op::Block(f, v) => block(fs[f], v),
            Op::Release(f) => {
                while called[f].load(SeqCst) < waits(f) {
                    std::thread::sleep(Duration::from_micros(20));
                }
                q_wait(0, fs[f], u64::MAX);
            }
        };
        trace::start();
        let t = Instant::now();
        std::thread::scope(|sc| {
            sc.spawn(|| {
                let mut said = false;
                while !done.load(Relaxed) {
                    std::thread::sleep(Duration::from_millis(10));
                    let state = |what: &str| {
                        println!("{what}: round {r}, calls left per queue and CPU {:?}", left.each_ref().map(|x| x.load(Relaxed)));
                        println!("  fences {:?}", fs.iter().map(|f| unsafe { handles::fence(*f) }.unwrap().event().signaledValue() as i64).collect::<Vec<_>>());
                        for (i, q) in self.qs.iter().enumerate() {
                            let q = unsafe { handles::queue(*q) }.unwrap();
                            println!("  queue {i} ({:x}): done/submitted {:?}", Arc::as_ptr(&q) as usize & 0xffffff, q.timeline_values(&q.lock_now()));
                        }
                    };
                    if !said && t.elapsed() > STALL + Duration::from_millis(500) {
                        said = true;
                        state("STALL");
                        if std::env::var_os("QF_PRINT").is_some() {
                            println!("PROG {}", prog.print());
                        }
                        trace::print();
                    }
                    if t.elapsed() > Duration::from_secs(40) {
                        state("HANG");
                        println!("PROG {}", prog.print());
                        std::process::exit(9);
                    }
                }
            });
            let who = |q: usize| if q != CPU && serial { 0 } else { q };
            let hs: Vec<_> = (0..=CPU).filter(|&w| prog.0.iter().any(|x| who(x.0) == w)).map(|w| {
                let (step, left) = (&step, &left);
                sc.spawn(move || {
                    let ops = || prog.0.iter().filter(|x| who(x.0) == w);
                    left[w].store(ops().count(), Relaxed);
                    for &(q, op) in ops() {
                        step(q, op);
                        left[w].fetch_sub(1, Relaxed);
                    }
                })
            }).collect();
            hs.into_iter().for_each(|h| h.join().unwrap());
            for (f, &h) in fs.iter().enumerate() {
                let v = prog.0.iter().filter_map(|x| if let Op::Signal(g, v) = x.1 { (g == f).then_some(v) } else { None }).max();
                v.map(|v| block(h, v));
            }
            for &q in &self.qs {
                let q = unsafe { handles::queue(q) }.unwrap();
                while !q.wait_idle(&q.lock()) {}
            }
            done.store(true, Relaxed);
        });
        let t = t.elapsed();
        let mut bad = 0;
        for (k, want) in prog.expect(r) {
            let got = unsafe { (((self.mid.1 + k * CELL) as *const u64).read_volatile(), ((self.mid.1 + (k + 1) * CELL - 8) as *const u64).read_volatile()) };
            if got != (want, want) {
                bad += 1;
                if bad == 1 {
                    if std::env::var_os("QF_PRINT").is_some() {
                        println!("PROG {}", prog.print());
                    }
                    trace::print();
                }
                println!("BAD round {r} cell {k}: {:x} {:x}, not {want:x}", got.0, got.1);
            }
        }
        for f in fs {
            q_wait(0, f, u64::MAX);
            unsafe { handles::release(f) };
        }
        (t, bad)
    }
}

/// Far above what any program's sleeps add up to in one thread (about 40 ms), far below Metal's ~4 s.
const STALL: Duration = Duration::from_millis(1000);

/// What M4DX put on the Metal queues in this round, with times (only in test builds, only with QF_TRACE=1).
pub(crate) mod trace {
    use super::*;
    static ON: AtomicBool = AtomicBool::new(false);
    static LOG: std::sync::Mutex<(Option<Instant>, Vec<(u64, usize, String)>)> = std::sync::Mutex::new((None, Vec::new()));

    pub(crate) fn start() {
        if std::env::var_os("QF_TRACE").is_some() {
            *LOG.lock().unwrap() = (Some(Instant::now()), Vec::new());
            ON.store(true, Relaxed);
        }
    }

    pub(crate) fn add(queue: usize, f: impl FnOnce() -> String) {
        if ON.load(Relaxed) {
            let mut l = LOG.lock().unwrap();
            let t = l.0.unwrap().elapsed().as_micros() as u64;
            l.1.push((t, queue & 0xffffff, f()));
        }
    }

    /// GPU errors so far: the test must stop at the first.
    pub(super) static ERRORS: AtomicU64 = AtomicU64::new(0);

    pub(crate) fn done(queue: usize, value: u64, fb: &objc2::runtime::ProtocolObject<dyn objc2_metal::MTL4CommitFeedback>) {
        use objc2_metal::MTL4CommitFeedback;
        ERRORS.fetch_add(fb.error().is_some() as u64, SeqCst);
        add(queue, || format!("done {value} (ran {:.0} us)", (fb.GPUEndTime() - fb.GPUStartTime()) * 1e6));
    }

    pub(super) fn print() {
        if ON.load(Relaxed) {
            for (t, q, s) in &LOG.lock().unwrap().1 {
                println!("T {t:7} {q:6x} {s}");
            }
        }
    }
}

fn env(k: &str, d: u64) -> u64 {
    std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d)
}

/// Runs programs one after the other: (stalls, copies with wrong data).
fn run_all(progs: impl Iterator<Item = (u64, Prog)>, serial: bool) -> (usize, usize) {
    let rig = Rig::new();
    let (mut n, mut stalls, mut wrong, mut worst) = (0, 0, 0, Duration::ZERO);
    for (r, p) in progs {
        if let Err(e) = p.check(serial) {
            println!("SKIP round {r}: not a program D3D12 lets finish: {e}");
            continue;
        }
        let (t, bad) = rig.run(&p, r, serial);
        (n, wrong) = (n + 1, wrong + bad);
        if t > STALL {
            stalls += 1;
            println!("SLOW round {r}: {:.2} s, {bad} copies wrong", t.as_secs_f64());
            if std::env::var_os("QF_STOP").is_some() {
                break;
            }
        } else {
            worst = worst.max(t);
            if t > STALL / 4 {
                println!("LONG round {r}: {:.0} ms", t.as_secs_f64() * 1e3);
            }
        }
        let errors = trace::ERRORS.load(SeqCst);
        assert_eq!(errors, 0, "GPU error in round {r}: stop");
    }
    println!("RESULT gate {:?} gpu_event {:?} {}: {n} rounds, {stalls} stalls, {wrong} wrong copies, slowest other round {:.0} ms", std::env::var("M4DX_WAIT_GATE").ok(), std::env::var("M4DX_GPU_EVENT").ok(), if serial { "serial" } else { "threads" }, worst.as_secs_f64() * 1e3);
    (stalls, wrong)
}

/// Random programs, or those of QF_FILE.
#[test]
#[ignore = "needs the GPU for itself, minutes"]
fn random_programs() {
    let serial = std::env::var("QF_CALLS").is_ok_and(|v| v == "serial");
    let r = if let Ok(f) = std::env::var("QF_FILE") {
        let n = env("QF_REPEAT", 1);
        let l: Vec<Prog> = std::fs::read_to_string(f).unwrap().lines().filter(|l| !l.is_empty()).map(Prog::parse).collect();
        run_all((0..n).flat_map(|i| l.iter().enumerate().map(move |(k, p)| (i * 1000 + k as u64, p.clone())).collect::<Vec<_>>()), serial)
    } else {
        let (seed, mix) = (env("QF_SEED", 1), std::env::var_os("QF_NOMIX").is_none());
        let only: Vec<u64> = std::env::var("QF_ONLY").map(|l| l.split(',').map(|x| x.parse().unwrap()).collect()).unwrap_or_default();
        let n = env("QF_ROUNDS", 50);
        if std::env::var_os("QF_SHOW").is_some() {
            only.iter().for_each(|&r| println!("{}", random(seed, r, mix).print()));
            return;
        }
        run_all((0..n).map(|i| if only.is_empty() { i } else { only[i as usize % only.len()] }).map(|r| (r, random(seed, r, mix))), serial)
    };
    assert_eq!(r, (0, 0), "stalls, wrong copies");
}

/// The reduced programs, each on its own, called from one thread per queue and from one thread (research/queue_stall.md).
#[test]
#[ignore = "needs the GPU for itself, seconds"]
fn reduced_programs() {
    let mut p: Vec<String> = [
        // A Wait on the event of a queue that was asked for a higher value, and itself needs this Wait to end.
        "0w0:2 0s0:3 1z500 1w0:1 1s0:2 cz3000 cs0:1",
        "0w0:2 0s0:3 1z500 1w0:1 1s0:2 2z3000 2s0:1",
        // Queue 0's work done, but not reported while queue 1, whose event it waited on, sits in a Wait.
        "cf0 cs4:1 1w4:1 1u0:1 1s1:1 1w3:1 1u0:3 1s1:2 0w4:1 0w1:1 0u0:2 0s0:1 cb0:1 cs3:1",
    ].map(String::from).into();
    // `a_forward_behind_a_shared_signal`: queue 0 signals fence 4 (another queue waits on it) and then fence 0 after one commit, and waits
    // for the CPU, which waits for fence 0. The pause has to end between the GPU's signal and the commit's feedback.
    p.extend((0..60).map(|i| format!("1w4:1 cf0 cz1000 cs5:1 0w5:1 0u0:0 0s4:1 0s0:1 0z{} 0w3:1 cb0:1 cs3:1", i * 5)));
    // A chain of copies on queue 2, with a Signal behind and a Wait before each that the CPU ends a little later: Metal's queue barrier
    // alone can let the copy before the Wait and the one behind it run together (Queue::order_across_wait).
    p.extend((0..20).map(|i| {
        let links: Vec<String> = (0..60u64).map(|k| format!("2w4:{} 2m{k}:{} 2s2:{} cz{} cs4:{}", k + 1, k + 1, k + 2, (i * 37 + k * 17) % 61, k + 1)).collect();
        format!("cf0 cs3:1 2w3:1 2u0:0 2s2:1 {}", links.join(" "))
    }));
    let l: Vec<(u64, Prog)> = (0..5).flat_map(|i| p.iter().enumerate().map(move |(k, p)| (i * 1000 + k as u64, Prog::parse(p))).collect::<Vec<_>>()).collect();
    assert_eq!((run_all(l.iter().cloned(), false), run_all(l.into_iter(), true)), ((0, 0), (0, 0)), "(stalls, wrong copies) per queue and from one thread");
}

/// The checker itself, on programs whose answer is known. Needs no GPU.
#[test]
fn check_knows_deadlocks_and_undefined_order() {
    let c = |s: &str, serial| Prog::parse(s).check(serial);
    let ok = |s: &str| assert_eq!((c(s, false), c(s, true)), (Ok(()), Ok(())), "{s}");
    let no = |s: &str, why: &str| assert!(c(s, false).is_err_and(|e| e.contains(why)), "{s}: {:?}", c(s, false));
    ok("0w0:1 1s0:1");
    ok("0w0:2 0s0:3 1w0:1 1s0:2 cs0:1");
    no("0w0:1", "nobody");
    no("0w0:1 0s0:1", "deadlock");
    no("0w0:1 0s1:1 1w1:1 1s0:1", "deadlock");
    no("0s0:1 1s0:2", "no fixed order");
    no("0s0:1 0s0:1", "no fixed order");
    no("0s0:2 0s0:1", "no fixed order");
    no("cf0 0u0:0", "before it is written");
    ok("cf0 cs0:1 0w0:1 0u0:0");
    // The drain blocks the thread that would signal later: a deadlock only if that thread is the only one.
    assert_eq!((c("0w0:1 0d 1s0:1", false), c("0w0:1 0d 1s0:1", true)), (Ok(()), Err("deadlock".into())));
    ok("0w5:3 cr5");
    for r in 0..2000 {
        let p = random(r % 7, r, r % 2 == 0);
        assert_eq!((p.check(false), p.check(true)), (Ok(()), Ok(())), "round {r}");
        assert_eq!(Prog::parse(&p.print()).0, p.0);
    }
}

