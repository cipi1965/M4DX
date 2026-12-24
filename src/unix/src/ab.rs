// SPDX-License-Identifier: LGPL-3.0-or-later
//! `M4DX_AB="NAME=a|b"`: compares values of an option inside ONE run of a game. The option changes at a frame
//! boundary, in blocks of a few seconds in random order, and every block writes one line of numbers to stderr, which
//! tools/ab-verdict.py turns into "real / not real / needs more blocks". Two launches differ by more than two blocks
//! of the same launch do in everything that isn't the option (streaming, heat, where the camera stopped).
//!
//! - `M4DX_AB="A=0|1"`; several options change together: `"A=0|1,B=8|4"` (arm 0 = A=0 B=8, arm 1 = A=1 B=4). Up to
//!   8 arms. The same value twice is an A/A comparison, whose answer must be "no difference": `"A=0|0|1"` runs that
//!   check and the real one side by side. The arm's value wins over the option's own variable.
//! - `M4DX_AB_BLOCK=5s` (or `300f`, frames): what one block measures. `M4DX_AB_DROP=1s`: left out after each change.
//! - `M4DX_AB_TRIGGER=<file>`: blocks run while the file exists (the driver creates it when the scene stands);
//!   without it they start at the first present. Before and after, arm 0 is in force.
//! - `M4DX_AB_BLOCKS=<n>`: stop after n blocks (`m4dx ab: done`). `M4DX_AB_SEED=<n>`: another order.
//!
//! Order: every group of consecutive blocks has each arm once, in random order, and the next group has them the other
//! way round (two arms: ABBA or BAAB), so a steady drift cancels.
//!
//! An option qualifies when changing its value needs no object made again and when nothing it left behind is wrong
//! under the other value. The ones here are read while a command list is encoded, so they change only while no queue
//! encodes an ExecuteCommandLists call (`encoding`): each call is encoded with one value from start to end. To add
//! one: a `static X: Opt` next to the code that reads it (`X.get()` / `X.on()` instead of a OnceLock) and an entry in
//! `REG`; set-up done once at start must look at `X.top()`, the largest value any arm uses.
//! Options that choose what is created (pipelines, textures, queues, threads that stay) don't qualify, nor does one
//! whose other value drops synchronisation; naming one is refused and nothing is compared.
use crate::stats;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock, RwLock, RwLockReadGuard, TryLockError};

/// Every option that can change while the game runs.
static REG: &[&Opt] = &[
    &crate::WAIT_SKIP_REACHED,
    &crate::gate::WAIT_GATE,
    &crate::queue::STATE_DIET,
    &crate::queue::BIND_DIET,
    &crate::queue::DISPATCH_OVERLAP,
    &crate::encode_pool::QUEUE_CHUNK,
    &crate::encode_pool::QUEUE_CHUNK_US,
    &crate::encode_pool::QUEUE_PAR_CHUNKS,
    &crate::encode_pool::QUEUE_THREADS,
];

// ---- options ------------------------------------------------------------------------------------

enum Kind {
    /// `1` is on; anything else is off.
    One,
    /// Anything but empty and `0` is on.
    Set,
    /// A number, clamped.
    Num { default: u64, min: u64, max: u64 },
    /// One of these words; its place is the value. Anything else is the first.
    Names(&'static [&'static str]),
}

/// An option read from its environment variable, or from M4DX_AB's arm in force.
pub struct Opt {
    pub name: &'static str,
    kind: Kind,
    cur: AtomicU64,
    top: AtomicU64,
}

const UNSET: u64 = u64::MAX;

impl Opt {
    const fn new(name: &'static str, kind: Kind) -> Opt {
        Opt { name, kind, cur: AtomicU64::new(UNSET), top: AtomicU64::new(UNSET) }
    }
    pub const fn one(name: &'static str) -> Opt {
        Opt::new(name, Kind::One)
    }
    pub const fn set(name: &'static str) -> Opt {
        Opt::new(name, Kind::Set)
    }
    pub const fn num(name: &'static str, default: u64, min: u64, max: u64) -> Opt {
        Opt::new(name, Kind::Num { default, min, max })
    }

    pub const fn names(name: &'static str, words: &'static [&'static str]) -> Opt {
        Opt::new(name, Kind::Names(words))
    }

    /// The value `v` as it is written in the variable.
    fn text(&self, v: u64) -> String {
        match self.kind {
            Kind::Names(w) => w.get(v as usize).map_or(v.to_string(), |w| w.to_string()),
            _ => v.to_string(),
        }
    }

    /// The value the variable `v` gives (None: not set).
    pub(crate) fn from_env(&self, v: Option<&str>) -> u64 {
        match self.kind {
            Kind::One => v.is_some_and(|v| v.trim() == "1") as u64,
            Kind::Set => v.is_some_and(|v| !v.is_empty() && v != "0") as u64,
            Kind::Num { default, min, max } => v.and_then(|v| v.trim().parse().ok()).unwrap_or(default).clamp(min, max),
            Kind::Names(w) => v.and_then(|v| w.iter().position(|x| *x == v.trim())).unwrap_or(0) as u64,
        }
    }

    /// An M4DX_AB value: only what plainly names one, so that a typo can't become an A/A comparison.
    fn from_arm(&self, v: &str) -> Option<u64> {
        if let Kind::Names(w) = self.kind {
            return w.iter().position(|x| *x == v.trim()).map(|i| i as u64);
        }
        let n: u64 = v.trim().parse().ok()?;
        match self.kind {
            Kind::One | Kind::Set => (n <= 1).then_some(n),
            Kind::Num { min, max, .. } => (min..=max).contains(&n).then_some(n),
            Kind::Names(_) => None,
        }
    }

    #[inline]
    pub fn get(&self) -> u64 {
        match self.cur.load(Relaxed) {
            UNSET => self.init().0,
            v => v,
        }
    }

    #[inline]
    pub fn on(&self) -> bool {
        self.get() != 0
    }

    /// The largest value the option has during this run.
    #[inline]
    pub fn top(&self) -> u64 {
        match self.top.load(Relaxed) {
            UNSET => self.init().1,
            v => v,
        }
    }

    #[cold]
    fn init(&self) -> (u64, u64) {
        let arms: Vec<u64> = config().map_or(Vec::new(), |c| c.arms.iter().filter_map(|a| a.iter().find(|(o, _)| o.name == self.name).map(|x| x.1)).collect());
        let env = || self.from_env(std::env::var(self.name).ok().as_deref());
        let first = arms.first().copied().unwrap_or_else(env);
        let top = arms.iter().copied().max().unwrap_or(first);
        self.top.store(top, Relaxed);
        // A block may have started since: its value stays.
        let _ = self.cur.compare_exchange(UNSET, first, Relaxed, Relaxed);
        (self.cur.load(Relaxed), top)
    }
}

// ---- M4DX_AB ------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Span {
    Ns(u64),
    Frames(u64),
}

impl Span {
    fn parse(s: &str) -> Option<Span> {
        let s = s.trim();
        let secs = |v: &str, k: f64| v.trim().parse::<f64>().ok().filter(|v| *v > 0.0 && *v < 1e6).map(|v| Span::Ns((v * k) as u64));
        if let Some(f) = s.strip_suffix('f') {
            f.trim().parse().ok().filter(|&n| n > 0).map(Span::Frames)
        } else if let Some(m) = s.strip_suffix("ms") {
            secs(m, 1e6)
        } else {
            secs(s.strip_suffix('s').unwrap_or(s), 1e9)
        }
    }
    /// `ns` and `frames` have reached 1/`part` of it.
    fn over(self, ns: u64, frames: u64, part: u64) -> bool {
        match self {
            Span::Ns(n) => ns >= n / part,
            Span::Frames(n) => frames >= n.div_ceil(part),
        }
    }
}

impl std::fmt::Display for Span {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Span::Ns(n) => write!(f, "{}ms", n / 1_000_000),
            Span::Frames(n) => write!(f, "{n}f"),
        }
    }
}

type Arm = Vec<(&'static Opt, u64)>;

struct Config {
    arms: Vec<Arm>,
    block: Span,
    drop: Span,
    seed: u64,
    blocks: u64,
    trigger: Option<String>,
}

/// `M4DX_AB` as arms.
fn parse(spec: &str, reg: &[&'static Opt]) -> Result<Vec<Arm>, String> {
    let mut arms: Vec<Arm> = Vec::new();
    for part in spec.split(',').filter(|p| !p.trim().is_empty()) {
        let (name, vals) = part.split_once('=').ok_or_else(|| format!("\"{part}\" is not NAME=a|b"))?;
        let name = name.trim();
        let opt = *reg.iter().find(|o| o.name == name).ok_or_else(|| {
            format!("{name} can't change while the game runs (these can: {})", reg.iter().map(|o| o.name).collect::<Vec<_>>().join(" "))
        })?;
        if arms.iter().flatten().any(|(o, _)| o.name == name) {
            return Err(format!("{name} is named twice"));
        }
        let vals: Vec<u64> = vals.split('|').map(|v| opt.from_arm(v).ok_or_else(|| format!("{name} has no value \"{v}\""))).collect::<Result<_, _>>()?;
        if !(2..=8).contains(&vals.len()) {
            return Err(format!("{name} needs 2 to 8 values, separated by |"));
        }
        if arms.is_empty() {
            arms = vec![Vec::new(); vals.len()];
        } else if arms.len() != vals.len() {
            return Err(format!("{name} has {} values, the option before it {}", vals.len(), arms.len()));
        }
        for (a, v) in arms.iter_mut().zip(vals) {
            a.push((opt, v));
        }
    }
    if arms.is_empty() { Err("no option".into()) } else { Ok(arms) }
}

/// The comparison M4DX_AB asks for. Reads no option (`Opt::init` calls it).
fn config() -> Option<&'static Config> {
    static C: OnceLock<Option<Config>> = OnceLock::new();
    C.get_or_init(|| {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let spec = var("M4DX_AB")?;
        let make = || -> Result<Config, String> {
            let arms = parse(&spec, REG)?;
            if !crate::encode_pool::deferred_submit() {
                return Err("needs M4DX_ENCODE_ASYNC=queue (the default)".into());
            }
            let span = |k: &str, d: &str| Span::parse(var(k).as_deref().unwrap_or(d)).ok_or_else(|| format!("{k}: not a time or a frame count (5s, 500ms, 300f)"));
            let int = |k: &str, d: u64| var(k).map_or(Ok(d), |v| v.trim().parse().map_err(|_| format!("{k}: not a number")));
            Ok(Config {
                arms,
                block: span("M4DX_AB_BLOCK", "5s")?,
                drop: span("M4DX_AB_DROP", "1s")?,
                seed: int("M4DX_AB_SEED", 1)?,
                blocks: int("M4DX_AB_BLOCKS", u64::MAX)?,
                trigger: var("M4DX_AB_TRIGGER"),
            })
        };
        match make() {
            Ok(c) => Some(c),
            Err(e) => {
                eprintln!("m4dx ab: refused, nothing is compared: {e}");
                None
            }
        }
    })
    .as_ref()
}

/// M4DX_AB is on (M4DX_STATS and the GPU clock are then on too).
pub fn on() -> bool {
    config().is_some()
}

/// Held while one ExecuteCommandLists call is encoded: the options don't change under it.
static ENCODING: RwLock<()> = RwLock::new(());

pub fn encoding() -> Option<RwLockReadGuard<'static, ()>> {
    on().then(|| ENCODING.read().unwrap_or_else(|e| e.into_inner()))
}

/// Puts `arm` in force, unless a queue keeps encoding for 20 ms (then the next present tries again: waiting without a
/// limit could wait for something only the presenting thread does).
fn apply(arm: &Arm) -> bool {
    for _ in 0..200 {
        let _g = match ENCODING.try_write() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_micros(100));
                continue;
            }
        };
        for (o, v) in arm {
            o.top(); // the start value is read first
            o.cur.store(*v, Relaxed);
        }
        return true;
    }
    false
}

/// The arm of block `k`: groups of `arms` blocks, each arm once, in random order; every second group is the one
/// before it reversed.
fn arm_at(seed: u64, arms: u64, k: u64) -> u64 {
    let (round, pos) = (k / (2 * arms), k % (2 * arms));
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ round.wrapping_mul(0xD1B5_4A32_D192_ED03);
    let mut rnd = || {
        // splitmix64
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    let mut p: Vec<u64> = (0..arms).collect();
    for i in (1..p.len()).rev() {
        p.swap(i, (rnd() % (i as u64 + 1)) as usize);
    }
    p[if pos < arms { pos } else { 2 * arms - 1 - pos } as usize]
}

// ---- blocks -------------------------------------------------------------------------------------

/// What is read at a block's two ends.
struct Edge {
    t: u64,
    totals: stats::Totals,
    /// CPU time of the presenting thread, and which one that is.
    app: (usize, u64),
}

impl Edge {
    fn now(t: u64) -> Edge {
        Edge { t, totals: stats::totals(), app: stats::this_thread_cpu() }
    }
}

struct Block {
    k: u64,
    arm: usize,
    a: Edge,
    b: Edge,
    /// Time between presents, ns.
    frames: Vec<u64>,
    clock: Option<crate::gpufreq::Clock>,
}

enum Phase {
    /// Waiting for the trigger file.
    Idle,
    /// The next block's arm isn't in force yet.
    Change,
    /// The first frames of a block: not measured. Since (time, present).
    Drop(u64, u64),
    Measure(Edge, u64, Vec<u64>),
    Done,
}

struct Run {
    phase: Phase,
    /// Presents seen, and the time of the last one.
    n: u64,
    last: u64,
    k: u64,
    /// Measured, and written once its GPU times have arrived.
    ready: Option<Block>,
}

static RUN: Mutex<Run> = Mutex::new(Run { phase: Phase::Idle, n: 0, last: 0, k: 0, ready: None });

/// GPU start and end of the commits since the last block was written (host clock, ns).
static SPANS: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

/// A commit's GPU time (stats::gpu_span).
pub fn gpu_span(start: f64, end: f64) {
    if on() {
        SPANS.lock().unwrap_or_else(|e| e.into_inner()).push(((start * 1e9) as u64, (end * 1e9) as u64));
    }
}

/// GPU busy ns within [a, b]: overlapping commits count once. Spans that ended before `b` are let go.
fn busy(spans: &mut Vec<(u64, u64)>, a: u64, b: u64) -> u64 {
    spans.sort_unstable();
    let (mut sum, mut at) = (0, a);
    for &(s, e) in spans.iter() {
        let (s, e) = (s.max(at), e.min(b));
        if e > s {
            sum += e - s;
            at = e;
        }
    }
    spans.retain(|&(_, e)| e > b);
    sum
}

/// Called at every present, on the thread that calls it, before its work.
pub fn on_present() {
    let Some(c) = config() else { return };
    RUN.lock().unwrap_or_else(|e| e.into_inner()).step(c, crate::idle::now_ns());
}

impl Run {
    fn step(&mut self, c: &Config, now: u64) {
        self.n += 1;
        let dt = now.saturating_sub(self.last);
        self.last = now;
        // The trigger file is looked at every 30 presents, and before each block's measurement.
        let there = || c.trigger.as_ref().is_none_or(|p| std::path::Path::new(p).exists());
        let look = c.trigger.is_some() && self.n.is_multiple_of(30);
        match &mut self.phase {
            Phase::Done => {
                // The last block still waits for its GPU times.
                if self.ready.as_ref().is_some_and(|b| now.saturating_sub(b.b.t) > 500_000_000) {
                    self.write(c);
                    eprintln!("m4dx ab: done blocks={}", self.k);
                }
                return;
            }
            Phase::Idle => {
                if c.trigger.is_some() && !(look && there()) {
                    return;
                }
                let names: Vec<String> = c.arms.iter().enumerate().map(|(i, a)| format!("{i}={}", label(a))).collect();
                eprintln!("m4dx ab: start arms={} {} block={} drop={} seed={}", c.arms.len(), names.join(" "), c.block, c.drop, c.seed);
                SPANS.lock().unwrap_or_else(|e| e.into_inner()).clear();
                self.phase = Phase::Change;
            }
            Phase::Change => {}
            Phase::Drop(t, n) => {
                let (ns, frames) = (now - *t, self.n - *n);
                if self.ready.is_some() && c.drop.over(ns, frames, 2) {
                    self.write(c);
                } else if frames >= 3 && c.drop.over(ns, frames, 1) {
                    if !there() {
                        return self.stop(c, "the trigger file is gone");
                    }
                    // The GPU clock counts from here.
                    crate::gpufreq::measure(&CLOCK);
                    let now = crate::idle::now_ns();
                    self.last = now;
                    self.phase = Phase::Measure(Edge::now(now), self.n, Vec::with_capacity(4096));
                }
            }
            Phase::Measure(a, n, frames) => {
                frames.push(dt);
                if !c.block.over(now - a.t, self.n - *n, 1) {
                    if look && !there() {
                        self.stop(c, "the trigger file is gone");
                    }
                    return;
                }
                let b = Edge::now(now);
                let clock = crate::gpufreq::measure(&CLOCK);
                let Phase::Measure(a, _, frames) = std::mem::replace(&mut self.phase, Phase::Change) else { unreachable!() };
                self.ready = Some(Block { k: self.k, arm: arm_at(c.seed, c.arms.len() as u64, self.k) as usize, a, b, frames, clock });
                self.k += 1;
                if self.k >= c.blocks {
                    apply(&c.arms[0]);
                    self.phase = Phase::Done;
                    return;
                }
            }
        }
        if matches!(self.phase, Phase::Change) && apply(&c.arms[arm_at(c.seed, c.arms.len() as u64, self.k) as usize]) {
            self.phase = Phase::Drop(now, self.n);
        }
    }

    /// Back to arm 0; a later trigger goes on with the next block. The block being measured is thrown away.
    fn stop(&mut self, c: &Config, why: &str) {
        if self.ready.is_some() {
            self.write(c);
        }
        apply(&c.arms[0]);
        eprintln!("m4dx ab: stopped after {} blocks: {why}", self.k);
        // A group cut short has no partner for its blocks: the next one starts afresh.
        self.k = self.k.next_multiple_of(2 * c.arms.len() as u64);
        self.phase = Phase::Idle;
    }

    fn write(&mut self, c: &Config) {
        let Some(b) = self.ready.take() else { return };
        let gpu = busy(&mut SPANS.lock().unwrap_or_else(|e| e.into_inner()), b.a.t, b.b.t);
        eprintln!("{}", line(c, b, gpu));
    }
}

static CLOCK: Mutex<Option<usize>> = Mutex::new(None);

fn label(a: &Arm) -> String {
    a.iter().map(|(o, v)| format!("{}:{}", o.name, o.text(*v))).collect::<Vec<_>>().join("+")
}

/// The `q` quantile of sorted frame times, in ms.
fn quantile(v: &[u64], q: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v[((q * v.len() as f64).ceil() as usize).clamp(1, v.len()) - 1] as f64 / 1e6
}

/// One block as `m4dx ab: key=value ...`. Times are ms, and per frame from `ft` on: ft (mean) and p50..max the time
/// between presents; slow, frames over 1.5 x p50; gpu, the GPU busy time (overlaps once); mhz, the GPU clock while
/// busy; mcyc = gpu x mhz, what the GPU had to do whatever its clock; submit, the queues' threads in their ops, and
/// submit_cpu their CPU time; layer, the game's threads inside ExecuteCommandLists, Signal, Wait and Present;
/// drain, the part of it spent waiting for a queue's thread; app_cpu, CPU time of the thread that presents (the
/// game's own work included); then counts.
fn line(c: &Config, b: Block, gpu_ns: u64) -> String {
    let mut f = b.frames;
    let n = f.len().max(1) as f64;
    let sum: u64 = f.iter().sum();
    f.sort_unstable();
    let p50 = quantile(&f, 0.5);
    let slow = f.iter().filter(|&&x| x as f64 / 1e6 > p50 * 1.5).count();
    let d = b.b.totals.since(&b.a.totals);
    let ms = |s: usize| d.ns(s) as f64 / 1e6 / n;
    let cnt = |s: usize| d.n(s) as f64 / n;
    let gpu = gpu_ns as f64 / 1e6 / n;
    let arms = c.arms.len() as u64;
    let mut s = format!(
        "m4dx ab: block={} group={} arm={} set={} t={:.1} ms={:.0} frames={} ft={:.4} p50={:.3} p90={:.3} p95={:.3} p99={:.3} max={:.2} slow={} gpu={:.4}",
        b.k,
        b.k / arms,
        b.arm,
        label(&c.arms[b.arm]),
        b.a.t as f64 / 1e9,
        (b.b.t - b.a.t) as f64 / 1e6,
        f.len(),
        sum as f64 / 1e6 / n,
        p50,
        quantile(&f, 0.9),
        quantile(&f, 0.95),
        quantile(&f, 0.99),
        f.last().copied().unwrap_or(0) as f64 / 1e6,
        slow,
        gpu
    );
    if let Some(k) = b.clock {
        s += &format!(" mhz={:.0} mcyc={:.4}", k.mhz, gpu * k.mhz / 1e3);
    }
    s += &format!(
        " submit={:.4} submit_cpu={:.4} layer={:.4} drain={:.4}",
        ms(stats::SUBMIT_THREAD),
        ms(stats::SUBMIT_THREAD_CPU) + ms(stats::QUEUE_PAR_CPU),
        ms(stats::SUBMIT) + ms(stats::QUEUE_SIGNAL) + ms(stats::QUEUE_WAIT) + ms(stats::PRESENT),
        ms(stats::QUEUE_DRAIN)
    );
    if b.a.app.0 == b.b.app.0 {
        s += &format!(" app_cpu={:.4}", b.b.app.1.saturating_sub(b.a.app.1) as f64 / 1e6 / n);
    }
    s + &format!(
        " commits={:.2} encoders={:.2} barriers={:.2} psos={} gpu_errors={}",
        cnt(stats::COMMITS),
        cnt(stats::ENCODERS),
        cnt(stats::BARRIERS),
        d.n(stats::PSO_GRAPHICS) + d.n(stats::PSO_COMPUTE),
        d.n(stats::GPU_ERRORS)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    static A: Opt = Opt::one("T_A");
    static B: Opt = Opt::num("T_B", 8, 0, 100);
    static C: Opt = Opt::set("T_C");

    fn vals(s: &str) -> Vec<Vec<u64>> {
        parse(s, &[&A, &B, &C]).unwrap().iter().map(|a| a.iter().map(|x| x.1).collect()).collect()
    }

    #[test]
    fn spec() {
        assert_eq!(vals("T_A=0|1"), [[0], [1]]);
        assert_eq!(vals("T_A=0|0|1, T_B=8|8|4"), [[0, 8], [0, 8], [1, 4]]);
        for bad in ["", "T_A", "T_A=1", "T_X=0|1", "T_A=0|2", "T_A=0|", "T_B=8|101", "T_A=0|1,T_B=1|2|3", "T_A=0|1,T_A=1|0"] {
            assert!(parse(bad, &[&A, &B, &C]).is_err(), "{bad}");
        }
        // Named values, by name only.
        let arms = parse("M4DX_WAIT_GATE=0|hold|owner", REG).unwrap();
        assert_eq!(arms.iter().map(label).collect::<Vec<_>>(), ["M4DX_WAIT_GATE:0", "M4DX_WAIT_GATE:hold", "M4DX_WAIT_GATE:owner"]);
        assert!(parse("M4DX_WAIT_GATE=0|2", REG).is_err() && parse("M4DX_WAIT_GATE=0|holt", REG).is_err());
        assert!(parse("M4DX_RT_COMPRESS=0|1", REG).err().unwrap().contains("can't change while the game runs"));
    }

    #[test]
    fn env_values_as_before() {
        for (v, on) in [(None, 0), (Some("1"), 1), (Some("0"), 0), (Some(""), 0), (Some("yes"), 0)] {
            assert_eq!(A.from_env(v), on);
        }
        for (v, on) in [(None, 0), (Some("1"), 1), (Some("0"), 0), (Some(""), 0), (Some("yes"), 1)] {
            assert_eq!(C.from_env(v), on);
        }
        for (v, n) in [(None, 8), (Some("4"), 4), (Some(" 0 "), 0), (Some("x"), 8), (Some("1000"), 100)] {
            assert_eq!(B.from_env(v), n);
        }
    }

    #[test]
    fn spans() {
        assert_eq!(Span::parse("5"), Some(Span::Ns(5_000_000_000)));
        assert_eq!(Span::parse("2.5s"), Some(Span::Ns(2_500_000_000)));
        assert_eq!(Span::parse("500ms"), Some(Span::Ns(500_000_000)));
        assert_eq!(Span::parse("300f"), Some(Span::Frames(300)));
        for bad in ["", "0", "f", "-1", "0f", "x"] {
            assert_eq!(Span::parse(bad), None, "{bad}");
        }
        assert!(Span::Frames(5).over(0, 3, 2) && !Span::Frames(5).over(0, 2, 2));
    }

    #[test]
    fn order() {
        for arms in 2..=4u64 {
            let mut first = vec![0; arms as usize];
            for round in 0..300 {
                let g: Vec<u64> = (0..2 * arms).map(|i| arm_at(7, arms, round * 2 * arms + i)).collect();
                let mut s = g[..arms as usize].to_vec();
                s.sort_unstable();
                assert_eq!(s, (0..arms).collect::<Vec<_>>());
                assert!((0..arms as usize).all(|i| g[i] == g[2 * arms as usize - 1 - i]));
                first[g[0] as usize] += 1;
            }
            assert!(first.iter().all(|&n| n > 300 / arms / 2), "{first:?}");
        }
        assert_ne!((0..64).map(|k| arm_at(1, 2, k)).collect::<Vec<_>>(), (0..64).map(|k| arm_at(2, 2, k)).collect::<Vec<_>>());
    }

    #[test]
    fn gpu_busy() {
        let mut s = vec![(50, 60), (0, 20), (10, 30), (12, 15), (90, 120), (130, 140)];
        // Within 10..100: 10-30, 50-60, 90-100.
        assert_eq!(busy(&mut s, 10, 100), 40);
        // What reaches past the end is kept for the next block.
        assert_eq!(s, [(90, 120), (130, 140)]);
        assert_eq!(busy(&mut s, 100, 200), 30);
    }

    /// The whole state machine on a made-up clock: every block measures its own frames only.
    #[test]
    fn blocks() {
        let c = Config { arms: parse("T_A=0|1", &[&A]).unwrap(), block: Span::Frames(10), drop: Span::Frames(4), seed: 3, blocks: 4, trigger: None };
        let mut r = Run { phase: Phase::Idle, n: 0, last: 0, k: 0, ready: None };
        let mut seen: Vec<(u64, u64)> = Vec::new();
        for _ in 0..200 {
            let now = crate::idle::now_ns();
            r.step(&c, now);
            if let Some(b) = &r.ready {
                if seen.last().is_none_or(|s| s.0 != b.k) {
                    assert_eq!(b.frames.len(), 10);
                    assert!(b.b.t >= b.a.t && b.frames.iter().sum::<u64>() == b.b.t - b.a.t);
                    seen.push((b.k, b.arm as u64));
                }
            }
            if let Phase::Measure(..) = r.phase {
                assert_eq!(A.get(), arm_at(3, 2, r.k));
            }
        }
        assert_eq!(seen, (0..4).map(|k| (k, arm_at(3, 2, k))).collect::<Vec<_>>());
        assert!(matches!(r.phase, Phase::Done));
        assert_eq!((A.get(), A.top()), (0, 0)); // top: M4DX_AB isn't set in this process
    }

    #[test]
    fn change_waits_for_encoding() {
        let g = ENCODING.read().unwrap();
        let arm: Arm = vec![(&B, 5)];
        assert!(!apply(&arm));
        drop(g);
        assert!(apply(&arm));
        assert_eq!(B.get(), 5);
    }
}
