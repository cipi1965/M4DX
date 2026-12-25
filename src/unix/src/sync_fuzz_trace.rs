// SPDX-License-Identifier: LGPL-3.0-or-later
//! For sync_fuzz.rs: records the Metal calls the encoder makes (by wrapping the methods of Metal's encoder classes in
//! this process) and works out from the barriers among them which command waits for which.
//!
//! The rules of Metal 4 as this repo has measured them (research/m3vm4_sync.md, bench/ovbarrier.m, bench/fvbarrier.m):
//! - a queue barrier in an encoder makes its later commands' `before` stages wait for the `after` stages of all
//!   earlier encoders; at the encoder's start it also covers the attachments' load;
//! - a producer barrier makes the `before` stages of all later encoders wait for the `after` stages of the encoder so far;
//! - an encoder barrier orders commands of one encoder; not fragment work before vertex work;
//! - not fragment work after fragment work of one pass either: at other pixels it has no effect on an M2 Pro
//!   (sync_fuzz_in_pass; FUZZ_INPASS=1: relied on);
//! - Apple GPUs run the vertex work of a whole render encoder before its fragment work (FUZZ_STRICT=1: not relied on);
//! - waits are transitive, also through a stage of an encoder that did nothing. Apple's documentation doesn't guarantee
//!   that. FUZZ_DOC=1 goes by the documentation instead ("A barrier orders work, not other barriers",
//!   MTL4CommandEncoder): waits combine only through work; a queue barrier's `before` also covers later encoders, a
//!   producer barrier's `after` also earlier ones.
use super::*;
use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use std::cell::{Cell, RefCell};
use std::sync::atomic::AtomicUsize;

/// What a command of the program touches in a shader (attachments and copies are read off the Metal calls).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Who {
    Vertex,
    Fragment,
    Dispatch,
    /// A kernel of M4DX's own for the command.
    Own,
}

#[derive(Clone, Copy, Debug)]
pub struct Access {
    pub mem: u32,
    pub lo: u64,
    pub hi: u64,
    pub who: Who,
    pub write: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum What {
    Draw,
    Dispatch,
    /// dispatchThreads: only M4DX's own kernels use it.
    Own,
    /// (resource, first byte, end) of the source and the destination.
    Copy((usize, u64, u64), (usize, u64, u64)),
}

#[derive(Clone, Debug)]
pub enum Ev {
    /// A render encoder or not, its attachments' textures, the record it was opened at.
    Open(bool, Vec<usize>, u32),
    End,
    Queue(MTLStages, MTLStages),
    Producer(MTLStages, MTLStages),
    Encoder(MTLStages, MTLStages),
    Cmd(u32, What),
}

thread_local! {
    static LOG: RefCell<Option<Vec<Ev>>> = const { RefCell::new(None) };
    static POS: Cell<u32> = const { Cell::new(0) };
    static PAIRS: Cell<u64> = const { Cell::new(0) };
}

pub fn at(pos: u32) {
    POS.set(pos);
}

pub fn start() {
    LOG.set(Some(Vec::new()));
}

pub fn stop() -> Vec<Ev> {
    LOG.take().unwrap_or_default()
}

/// A number for the encoding: the same calls with the same stages give the same one.
pub fn digest(events: &[Ev], mut h: u64) -> u64 {
    let mut add = |v: u64| h = (h ^ v).wrapping_mul(0x100_0000_01b3).rotate_left(23);
    for e in events {
        match e {
            Ev::Open(r, a, _) => [1, *r as u64, a.len() as u64].into_iter().for_each(&mut add),
            Ev::End => add(2),
            Ev::Queue(a, b) => [3, a.0 as u64, b.0 as u64].into_iter().for_each(&mut add),
            Ev::Producer(a, b) => [4, a.0 as u64, b.0 as u64].into_iter().for_each(&mut add),
            Ev::Encoder(a, b) => [5, a.0 as u64, b.0 as u64].into_iter().for_each(&mut add),
            Ev::Cmd(p, w) => [6, *p as u64, matches!(w, What::Copy(..)) as u64].into_iter().for_each(&mut add),
        }
    }
    h
}

/// Conflicting pairs of commands checked so far on this thread.
pub fn pairs() -> u64 {
    PAIRS.get()
}

fn rec(f: impl FnOnce() -> Ev) {
    LOG.with_borrow_mut(|l| {
        if let Some(l) = l {
            l.push(f());
        }
    });
}

fn cmd(w: What) {
    rec(|| Ev::Cmd(POS.get(), w));
}

/// Every wrapper installed, so a method two classes inherit is wrapped once.
static OURS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

fn wrap(cls: &AnyClass, sel: Sel, ours: usize, orig: &AtomicUsize) {
    let m = cls.instance_method(sel).unwrap_or_else(|| panic!("{cls:?} has no {sel:?}"));
    let now = m.implementation() as usize;
    let mut o = OURS.lock().unwrap();
    if o.contains(&now) {
        return;
    }
    orig.store(now, Relaxed);
    o.push(ours);
    // SAFETY: `ours` has the method's signature and calls the implementation it replaces.
    unsafe { m.set_implementation(std::mem::transmute::<usize, Imp>(ours)) };
}

/// Wraps `$sel` of `$cls` in a function that runs `$rec` first.
macro_rules! hook {
    ($cls:expr, $sel:expr, ($($a:ident: $t:ty),*) $(-> $r:ty)?, $rec:expr) => {{
        static ORIG: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C-unwind" fn w(this: *mut AnyObject, sel: Sel, $($a: $t),*) $(-> $r)? {
            $rec;
            let f: unsafe extern "C-unwind" fn(*mut AnyObject, Sel, $($t),*) $(-> $r)? = unsafe { std::mem::transmute(ORIG.load(Relaxed)) };
            unsafe { f(this, sel, $($a),*) }
        }
        wrap($cls, $sel, w as *const () as usize, &ORIG);
    }};
}

fn texture_mem(t: Option<Retained<ProtocolObject<dyn MTLTexture>>>, out: &mut Vec<usize>) {
    if let Some(t) = t {
        out.push(&*t as *const _ as *const u8 as usize);
    }
}

type Obj = *mut AnyObject;

/// Wraps the encoder methods M4DX uses, once per process.
pub fn install(device: &Arc<Device>) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let alloc = device.mtl.newCommandAllocator().unwrap();
        let cb = device.mtl.newCommandBuffer().unwrap();
        cb.beginCommandBufferWithAllocator(&alloc);
        let class = |o: *const u8| unsafe { &*(o as *const AnyObject) }.class();
        let c = cb.computeCommandEncoder().unwrap();
        let cc = class(&*c as *const _ as *const u8);
        c.endEncoding();
        let t = crate::device::Texture::create(device, 16, 16, 28, 1, 1, 1).unwrap();
        let rp = MTL4RenderPassDescriptor::new();
        unsafe { rp.colorAttachments().objectAtIndexedSubscript(0) }.setTexture(Some(&t.mtl));
        let r = cb.renderCommandEncoderWithDescriptor(&rp).unwrap();
        let rc = class(&*r as *const _ as *const u8);
        r.endEncoding();
        let bc = class(&*cb as *const _ as *const u8);
        cb.endCommandBuffer();
        use objc2::sel;
        hook!(bc, sel!(computeCommandEncoder), () -> Obj, rec(|| Ev::Open(false, Vec::new(), POS.get())));
        hook!(bc, sel!(renderCommandEncoderWithDescriptor:), (d: *const MTL4RenderPassDescriptor) -> Obj, rec(|| {
            let mut v = Vec::new();
            let d = unsafe { &*d };
            for i in 0..8 {
                let a = unsafe { d.colorAttachments().objectAtIndexedSubscript(i) };
                texture_mem(a.texture(), &mut v);
                texture_mem(a.resolveTexture(), &mut v);
            }
            texture_mem(d.depthAttachment().texture(), &mut v);
            Ev::Open(true, v, POS.get())
        }));
        // M4DX opens none, MetalFX does (tail_tests.rs, scaler_barriers).
        hook!(bc, sel!(machineLearningCommandEncoder), () -> Obj, rec(|| Ev::Open(true, Vec::new(), POS.get())));
        // Twice: the two classes may have implementations of their own.
        hook!(cc, sel!(endEncoding), (), rec(|| Ev::End));
        hook!(rc, sel!(endEncoding), (), rec(|| Ev::End));
        hook!(cc, sel!(barrierAfterQueueStages:beforeStages:visibilityOptions:), (a: MTLStages, b: MTLStages, v: usize), rec(|| Ev::Queue(a, b)));
        hook!(rc, sel!(barrierAfterQueueStages:beforeStages:visibilityOptions:), (a: MTLStages, b: MTLStages, v: usize), rec(|| Ev::Queue(a, b)));
        hook!(cc, sel!(barrierAfterStages:beforeQueueStages:visibilityOptions:), (a: MTLStages, b: MTLStages, v: usize), rec(|| Ev::Producer(a, b)));
        hook!(rc, sel!(barrierAfterStages:beforeQueueStages:visibilityOptions:), (a: MTLStages, b: MTLStages, v: usize), rec(|| Ev::Producer(a, b)));
        hook!(cc, sel!(barrierAfterEncoderStages:beforeEncoderStages:visibilityOptions:), (a: MTLStages, b: MTLStages, v: usize), rec(|| Ev::Encoder(a, b)));
        hook!(rc, sel!(barrierAfterEncoderStages:beforeEncoderStages:visibilityOptions:), (a: MTLStages, b: MTLStages, v: usize), rec(|| Ev::Encoder(a, b)));
        hook!(cc, sel!(dispatchThreadgroups:threadsPerThreadgroup:), (n: MTLSize, t: MTLSize), cmd(What::Dispatch));
        hook!(cc, sel!(dispatchThreadgroupsWithIndirectBuffer:threadsPerThreadgroup:), (a: u64, t: MTLSize), cmd(What::Dispatch));
        hook!(cc, sel!(dispatchThreads:threadsPerThreadgroup:), (n: MTLSize, t: MTLSize), cmd(What::Own));
        const ALL: u64 = u64::MAX;
        hook!(cc, sel!(copyFromBuffer:sourceOffset:toBuffer:destinationOffset:size:), (s: Obj, so: usize, d: Obj, o: usize, n: usize),
            cmd(What::Copy((s as usize, so as u64, (so + n) as u64), (d as usize, o as u64, (o + n) as u64))));
        hook!(cc, sel!(copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toBuffer:destinationOffset:destinationBytesPerRow:destinationBytesPerImage:options:),
            (s: Obj, sl: usize, l: usize, or: MTLOrigin, sz: MTLSize, d: Obj, o: usize, row: usize, image: usize, opt: usize),
            cmd(What::Copy((s as usize, 0, ALL), (d as usize, o as u64, (o + image) as u64))));
        hook!(cc, sel!(copyFromBuffer:sourceOffset:sourceBytesPerRow:sourceBytesPerImage:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:options:),
            (s: Obj, o: usize, row: usize, image: usize, sz: MTLSize, d: Obj, sl: usize, l: usize, or: MTLOrigin, opt: usize),
            cmd(What::Copy((s as usize, o as u64, (o + image) as u64), (d as usize, 0, ALL))));
        hook!(cc, sel!(copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:),
            (s: Obj, sl: usize, l: usize, or: MTLOrigin, sz: MTLSize, d: Obj, dsl: usize, dl: usize, dor: MTLOrigin),
            cmd(What::Copy((s as usize, 0, ALL), (d as usize, 0, ALL))));
        hook!(cc, sel!(copyFromTexture:toTexture:), (s: Obj, d: Obj), cmd(What::Copy((s as usize, 0, ALL), (d as usize, 0, ALL))));
        hook!(cc, sel!(copyFromTexture:sourceSlice:sourceLevel:toTexture:destinationSlice:destinationLevel:sliceCount:levelCount:),
            (s: Obj, sl: usize, l: usize, d: Obj, dsl: usize, dl: usize, n: usize, m: usize),
            cmd(What::Copy((s as usize, 0, ALL), (d as usize, 0, ALL))));
        hook!(rc, sel!(drawPrimitives:vertexStart:vertexCount:), (p: usize, s: usize, n: usize), cmd(What::Own));
        hook!(rc, sel!(drawPrimitives:vertexStart:vertexCount:instanceCount:baseInstance:), (p: usize, s: usize, n: usize, i: usize, b: usize), cmd(What::Draw));
        hook!(rc, sel!(drawPrimitives:indirectBuffer:), (p: usize, a: u64), cmd(What::Draw));
    });
}

// ---- who waits for whom ----

const STAGES: [&str; 4] = ["vertex", "fragment", "dispatch", "blit"];
const V: usize = 0;
const F: usize = 1;
const D: usize = 2;
const B: usize = 3;

fn stages(s: MTLStages) -> impl Iterator<Item = usize> + Clone {
    [MTLStages::Vertex, MTLStages::Fragment, MTLStages::Dispatch, MTLStages::Blit].into_iter().enumerate().filter(move |(_, m)| s.contains(*m)).map(|(i, _)| i)
}

#[derive(Clone, Default)]
struct Bits(Vec<u64>);

impl Bits {
    fn or(&mut self, o: &Bits) {
        if self.0.len() < o.0.len() {
            self.0.resize(o.0.len(), 0);
        }
        self.0.iter_mut().zip(&o.0).for_each(|(a, b)| *a |= b);
    }
    fn set(&mut self, i: usize) {
        if self.0.len() <= i / 64 {
            self.0.resize(i / 64 + 1, 0);
        }
        self.0[i / 64] |= 1 << (i % 64);
    }
    fn has(&self, i: usize) -> bool {
        self.0.get(i / 64).is_some_and(|w| w >> (i % 64) & 1 != 0)
    }
}

/// The work of one stage between two barriers of an encoder is one node: what is before it.
#[derive(Default)]
struct Graph {
    before: Vec<Bits>,
    /// FUZZ_DOC: whether the node has work (one without passes nothing on).
    work: Vec<bool>,
    doc: bool,
    /// The open encoder has attachments.
    attached: bool,
    /// Everything of the ended encoders, by stage, with what is before it.
    ended: [Bits; 4],
    /// What later encoders' stages wait for (producer barriers).
    later: [Bits; 4],
    /// The open encoder: what its next commands wait for, its nodes (stage, node), the current ones.
    waits: [Bits; 4],
    own: Vec<(usize, usize)>,
    now: [usize; 4],
    strict: bool,
}

impl Graph {
    fn segment(&mut self) {
        for s in 0..4 {
            let mut b = self.waits[s].clone();
            if s == F && !self.strict {
                b.or(&self.own([V].into_iter()));
            }
            if s == F {
                // A draw's fragment work comes after its own vertex work.
                b.or(&self.before[self.now[V]]);
                b.set(self.now[V]);
            }
            self.now[s] = self.before.len();
            self.own.push((s, self.before.len()));
            self.before.push(b);
            // The attachments' load and store are fragment work wherever in the pass.
            self.work.push(!self.doc || s == F && self.attached);
        }
    }

    fn own(&self, after: impl Iterator<Item = usize> + Clone) -> Bits {
        let mut b = Bits::default();
        for &(s, n) in &self.own {
            if self.work[n] && after.clone().any(|a| a == s) {
                b.or(&self.before[n]);
                b.set(n);
            }
        }
        b
    }
}

struct Touch {
    mem: u32,
    lo: u64,
    hi: u64,
    write: bool,
    node: usize,
    stage: usize,
    item: usize,
    cmd: usize,
    encoder: usize,
    attachment: bool,
}

pub struct Fault {
    pub a: (usize, &'static str),
    pub b: (usize, &'static str),
    pub mem: u32,
}

/// What `check` found.
pub struct Checked {
    pub faults: Vec<Fault>,
    /// (item, memory, written) of everything it saw touched.
    pub seen: Vec<(usize, u32, bool)>,
}

/// The conflicting pairs of commands in `events` that nothing orders. `map`: record number -> item; `accesses`: an
/// item's shader accesses; `find`: Metal resource -> memory.
pub fn check<'a>(events: &[Ev], map: &[usize], accesses: &dyn Fn(usize) -> &'a Vec<Access>, find: &dyn Fn(usize) -> Option<u32>) -> Checked {
    let mut g = Graph { strict: env("FUZZ_STRICT", 0) != 0, doc: env("FUZZ_DOC", 0) != 0, ..Default::default() };
    let distrust = env("FUZZ_INPASS", 0) == 0;
    let mut touched: Vec<Touch> = Vec::new();
    let mut faults: Vec<Fault> = Vec::new();
    let (mut render, mut encoder, mut item) = (false, 0, 0);
    let mut attachments: Vec<u32> = Vec::new();
    let mut opened = false;
    let mut add = |g: &Graph, t: Touch| {
        for a in &touched {
            let own_counters = t.mem != COUNTERS || (t.write && !a.write);
            if a.mem != t.mem || !(a.write || t.write) || a.lo >= t.hi || t.lo >= a.hi || a.cmd == t.cmd || (a.attachment && t.attachment && a.encoder == t.encoder) || !own_counters {
                continue;
            }
            PAIRS.set(PAIRS.get() + 1);
            if !g.before[t.node].has(a.node) && faults.len() < 50 {
                faults.push(Fault { a: (a.item, if a.attachment { "target" } else { STAGES[a.stage] }), b: (t.item, if t.attachment { "target" } else { STAGES[t.stage] }), mem: t.mem });
            }
        }
        touched.push(t);
    };
    for (n, e) in events.iter().enumerate() {
        match e {
            Ev::Open(r, att, pos) => {
                item = map.get(*pos as usize).copied().unwrap_or(item);
                (render, opened) = (*r, false);
                encoder += 1;
                g.own.clear();
                g.waits = g.later.clone();
                attachments = att.iter().filter_map(|a| find(*a)).collect();
                g.attached = !att.is_empty();
                g.segment_first();
            }
            Ev::Queue(a, b) => {
                let mut w = Bits::default();
                stages(*a).for_each(|s| w.or(&g.ended[s]));
                stages(*b).for_each(|s| g.waits[s].or(&w));
                if g.doc {
                    stages(*b).for_each(|s| g.later[s].or(&w));
                }
                g.segment();
            }
            Ev::Producer(a, b) => {
                let mut w = g.own(stages(*a));
                if g.doc {
                    stages(*a).for_each(|s| w.or(&g.ended[s]));
                }
                stages(*b).for_each(|s| g.later[s].or(&w));
            }
            Ev::Encoder(a, b) => {
                for s in stages(*b) {
                    let w = g.own(stages(*a).filter(|&x| !(render && x == F && (s == V || s == F && distrust))));
                    g.waits[s].or(&w);
                }
                g.segment();
            }
            Ev::End | Ev::Cmd(..) => {
                if let Ev::Cmd(pos, _) = e {
                    item = map.get(*pos as usize).copied().unwrap_or(item);
                }
                // The attachments: loaded before the first command, stored at the end.
                if !opened || matches!(e, Ev::End) {
                    opened = true;
                    for &mem in &attachments {
                        add(&g, Touch { mem, lo: 0, hi: u64::MAX, write: true, node: g.now[F], stage: F, item, cmd: n, encoder, attachment: true });
                    }
                }
                let Ev::Cmd(_, what) = e else {
                    for &(s, k) in g.own.iter().filter(|o| g.work[o.1]) {
                        g.ended[s].or(&g.before[k]);
                        g.ended[s].set(k);
                    }
                    continue;
                };
                for s in match what {
                    What::Copy(..) => &[B][..],
                    What::Draw => &[V, F],
                    What::Own if render => &[V, F],
                    What::Dispatch | What::Own => &[D],
                } {
                    let k = g.now[*s];
                    g.work[k] = true;
                }
                let mut one = |g: &Graph, mem, lo, hi, write, stage| add(g, Touch { mem, lo, hi, write, node: g.now[stage], stage, item, cmd: n, encoder, attachment: false });
                match what {
                    What::Copy(s, d) => {
                        if let Some(m) = find(s.0) {
                            one(&g, m, s.1, s.2, false, B);
                        }
                        if let Some(m) = find(d.0) {
                            one(&g, m, d.1, d.2, true, B);
                        }
                    }
                    What::Own if !render => {
                        let own: Vec<Access> = accesses(item).iter().copied().filter(|a| a.who == Who::Own).collect();
                        for a in &own {
                            one(&g, a.mem, a.lo, a.hi, a.write, D);
                        }
                        if own.is_empty() {
                            // The occlusion queries' arithmetic, whatever command it was encoded at.
                            one(&g, QUERIES, 0, u64::MAX, true, D);
                            one(&g, COUNTERS, 0, u64::MAX, true, D);
                        }
                    }
                    What::Own => {}
                    What::Draw | What::Dispatch => {
                        for a in accesses(item).iter().filter(|a| a.who != Who::Own) {
                            let s = match a.who {
                                Who::Vertex => V,
                                Who::Fragment => F,
                                _ => D,
                            };
                            one(&g, a.mem, a.lo, a.hi, a.write, s);
                        }
                    }
                }
            }
        }
    }
    Checked { faults, seen: touched.iter().map(|t| (t.item, t.mem, t.write)).collect() }
}

/// By (kind, after, before): of how many barriers `check` notices the loss, and how many there are.
pub type Power = std::collections::BTreeMap<(&'static str, usize, usize), (u32, u32)>;

/// Counts into `out` which barriers of `events` are needed. Those of a run of barriers one by one.
pub fn needed<'a>(events: &[Ev], map: &[usize], accesses: &dyn Fn(usize) -> &'a Vec<Access>, find: &dyn Fn(usize) -> Option<u32>, out: &mut Power) {
    let before = check(events, map, accesses, find).faults.len();
    for i in 0..events.len() {
        let key = match &events[i] {
            Ev::Queue(a, b) => ("queue", a.0 as usize, b.0 as usize),
            Ev::Producer(a, b) => ("producer", a.0 as usize, b.0 as usize),
            Ev::Encoder(a, b) => ("encoder", a.0 as usize, b.0 as usize),
            _ => continue,
        };
        let mut less = events.to_vec();
        less.remove(i);
        let e = out.entry(key).or_default();
        e.0 += (check(&less, map, accesses, find).faults.len() > before) as u32;
        e.1 += 1;
    }
}

impl Graph {
    /// The first segment of an encoder.
    fn segment_first(&mut self) {
        // `segment` looks at the current vertex node: a fresh one, so nothing of the encoder before leaks in.
        self.now[V] = self.before.len();
        self.before.push(self.waits[V].clone());
        self.work.push(false);
        self.segment();
    }
}
