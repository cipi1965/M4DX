// SPDX-License-Identifier: LGPL-3.0-or-later
//! Diagnostic GPU-time profile per encoder and per draw/dispatch (`M4DX_PROFILE_SHADERS=<csv>`).
//!
//! Every render/compute encoder gets a precise timestamp when it opens and before it ends, and
//! every draw/dispatch one before and one after it (Metal 4 counter heap, precise granularity:
//! this serialises the work, so absolute times are an upper bound; the ranking is what counts).
//! `frame_end()` (called by m4dx-replay after each frame's GPU work completed) reads the finished
//! slots; `finish()` writes one CSV row per sample: frame, kind, VS/CS hash, PS hash, draws, ns.
//! Off: one relaxed load per hook.
use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use objc2::runtime::ProtocolObject;
use objc2_metal::*;

use crate::device::Mtl;

/// Metal caps a timestamp heap at 4096 entries, and the number of heaps: up to MAX_HEAPS of them.
const PER_HEAP: usize = 4096;
const MAX_HEAPS: usize = 16;

pub const DRAW: u8 = 0;
pub const DISPATCH: u8 = 1;
pub const RENDER_ENC: u8 = 2;
pub const COMPUTE_ENC: u8 = 3;

struct Rec {
    a: usize,
    b: usize,
    kind: u8,
    h: [u64; 2],
    n: u32,
}

struct Prof {
    heaps: Vec<Mtl<ProtocolObject<dyn MTL4CounterHeap>>>,
    next: AtomicUsize,
    ns_per_tick: f64,
    pending: Mutex<VecDeque<Rec>>,
    rows: Mutex<Vec<String>>,
    path: String,
}
unsafe impl Send for Prof {}
unsafe impl Sync for Prof {}

static STATE: AtomicU8 = AtomicU8::new(0); // 0 unknown, 1 off, 2 on
static PROF: OnceLock<Option<Prof>> = OnceLock::new();
static FRAME: AtomicUsize = AtomicUsize::new(0);

#[inline]
pub fn on() -> bool {
    match STATE.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let on = std::env::var_os("M4DX_PROFILE_SHADERS").is_some_and(|v| !v.is_empty());
            STATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
    }
}

fn prof(init: bool) -> Option<&'static Prof> {
    if !init {
        return PROF.get().and_then(|p| p.as_ref());
    }
    PROF.get_or_init(|| {
        let device = MTLCreateSystemDefaultDevice()?;
        let path = std::env::var("M4DX_PROFILE_SHADERS").ok()?;
        let d = MTL4CounterHeapDescriptor::new();
        d.setType(MTL4CounterHeapType::Timestamp);
        unsafe { d.setCount(PER_HEAP) };
        let mut heaps = Vec::new();
        for _ in 0..MAX_HEAPS {
            let Ok(heap) = device.newCounterHeapWithDescriptor_error(&d) else { break };
            unsafe { heap.invalidateCounterRange(objc2_foundation::NSRange { location: 0, length: PER_HEAP }) };
            heaps.push(Mtl(heap));
        }
        if heaps.is_empty() {
            eprintln!("m4dx: profile: no timestamp heap");
            return None;
        }
        let freq = device.queryTimestampFrequency() as f64;
        eprintln!("m4dx: shader profile on ({path}), {} slots, timestamp frequency {freq} Hz", heaps.len() * PER_HEAP);
        Some(Prof {
            heaps,
            next: AtomicUsize::new(0),
            ns_per_tick: 1e9 / freq.max(1.0),
            pending: Mutex::new(VecDeque::new()),
            rows: Mutex::new(Vec::new()),
            path,
        })
    })
    .as_ref()
}

fn slot(p: &Prof) -> usize {
    p.next.fetch_add(1, Ordering::Relaxed) % (p.heaps.len() * PER_HEAP)
}

/// A timestamp written into a render encoder after all its earlier fragment work.
pub fn render_mark(enc: &ProtocolObject<dyn MTL4RenderCommandEncoder>) -> Option<usize> {
    let p = prof(true)?;
    let s = slot(p);
    unsafe { enc.writeTimestampWithGranularity_afterStage_intoHeap_atIndex(MTL4TimestampGranularity::Precise, MTLRenderStages::Fragment, &p.heaps[s / PER_HEAP], s % PER_HEAP) };
    Some(s)
}

/// A timestamp written into a compute encoder after all its earlier work.
pub fn compute_mark(enc: &ProtocolObject<dyn MTL4ComputeCommandEncoder>) -> Option<usize> {
    let p = prof(true)?;
    let s = slot(p);
    unsafe { enc.writeTimestampWithGranularity_intoHeap_atIndex(MTL4TimestampGranularity::Precise, &p.heaps[s / PER_HEAP], s % PER_HEAP) };
    Some(s)
}

/// Records the interval between two marks.
pub fn record(a: Option<usize>, b: Option<usize>, kind: u8, h: [u64; 2], n: u32) {
    let (Some(a), Some(b), Some(p)) = (a, b, prof(false)) else { return };
    p.pending.lock().unwrap().push_back(Rec { a, b, kind, h, n });
}

/// After a frame's GPU work completed: reads the intervals whose timestamps were both written.
pub fn frame_end() {
    let Some(p) = PROF.get().and_then(|p| p.as_ref()) else { return };
    let frame = FRAME.fetch_add(1, Ordering::Relaxed);
    let slots = p.heaps.len() * PER_HEAP;
    let mut bytes = Vec::with_capacity(slots * 8);
    for h in &p.heaps {
        let Some(data) = (unsafe { h.resolveCounterRange(objc2_foundation::NSRange { location: 0, length: PER_HEAP }) }) else { return };
        bytes.extend_from_slice(unsafe { data.as_bytes_unchecked() });
    }
    if bytes.len() < slots * 8 {
        return;
    }
    let ts = |i: usize| u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap());
    let valid = |v: u64| v != 0 && v != u64::MAX;
    let mut pending = p.pending.lock().unwrap();
    let mut rows = p.rows.lock().unwrap();
    let mut keep = VecDeque::new();
    let mut used = Vec::new();
    while let Some(r) = pending.pop_front() {
        let (a, b) = (ts(r.a), ts(r.b));
        if valid(a) && valid(b) {
            let ns = (b.saturating_sub(a)) as f64 * p.ns_per_tick;
            rows.push(format!("{frame},{},{:016x},{:016x},{},{:.0}", r.kind, r.h[0], r.h[1], r.n, ns));
            used.push(r.a);
            used.push(r.b);
        } else if keep.len() < slots / 2 {
            keep.push_back(r);
        }
    }
    *pending = keep;
    for s in used {
        unsafe { p.heaps[s / PER_HEAP].invalidateCounterRange(objc2_foundation::NSRange { location: s % PER_HEAP, length: 1 }) };
    }
}

/// Writes the CSV (m4dx-replay, at exit).
pub fn finish() {
    let Some(p) = PROF.get().and_then(|p| p.as_ref()) else { return };
    let rows = p.rows.lock().unwrap();
    let Ok(f) = std::fs::File::create(&p.path) else { return };
    let mut w = std::io::BufWriter::new(f);
    let _ = writeln!(w, "frame,kind,h0,h1,n,ns");
    for r in rows.iter() {
        let _ = writeln!(w, "{r}");
    }
    eprintln!("m4dx: shader profile: {} samples in {}", rows.len(), p.path);
}
