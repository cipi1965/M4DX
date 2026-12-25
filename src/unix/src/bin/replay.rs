// SPDX-License-Identifier: LGPL-3.0-or-later
//! m4dx-replay: re-runs a frame capture (M4DX_CAPTURE, src/capture.rs) through this build of the unix side,
//! natively, without Wine or the game. Writes the presented images and GPU times. See research/replay.md.
//!
//! Usage: m4dx-replay <capture dir> <out dir> [--no-images] [--pso-bench THREADS[:LIMIT]] [--uav-barriers]
//!
//! --pso-bench: at the window start, creates the pipelines that existed before the window (HZD: 25,330;
//! at most LIMIT, in a fixed order) on THREADS threads, prints the wall time and exits: a load-time test
//! of pipeline creation. Run it twice to see warm caches.
//!
//! Handles, GPU virtual addresses and gpuResourceIDs differ between the live run and the replay, so the replayer
//! keeps old -> new maps and rewrites them in call params, command streams and shader-visible descriptor heaps.
use std::collections::{BTreeMap, HashMap};
use std::io::{BufWriter, Read, Write};
use std::mem::{offset_of, size_of};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use m4dxbridge::capture::fmt::*;
use m4dxbridge::capture::{STAGING, Stager, heap_alias, read_back_buffer, write_png};
use m4dxbridge::device::Mtl;
use m4dxbridge::handles::{self, Object};
use m4dxbridge::wire::*;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::*;

type Timing = Vec<(u64, f64, f64, usize)>;
static PSO_BENCH: std::sync::OnceLock<Option<(usize, usize)>> = std::sync::OnceLock::new();
/// --uav-barriers (patch_stream).
static UAV_BARRIERS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
/// --dealias-rt (evaluation only): placed colour render-target/UAV textures (and fully typed
/// depth-stencil ones) become committed textures, their window-start contents copied from the heap
/// through an alias in the capturing build's layout (PixelFormatView usage). For A/Bs of changes that alter a texture's heap size or
/// layout (M4DX_TEX_USAGE_NARROW), which a capture's baked-in placements can't take; both arms
/// must use it.
static DEALIAS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// --pso-bench: creates the deferred pipelines on `threads` threads; returns (created, failed, wall s).
fn pso_bench(pend: Vec<PendingPipe>, threads: usize) -> (usize, usize, f64) {
    let n = pend.len();
    let queue = Mutex::new(pend);
    let made = Mutex::new(Vec::new());
    let failed = std::sync::atomic::AtomicUsize::new(0);
    let lat = Mutex::new(Vec::with_capacity(n));
    let t = Instant::now();
    std::thread::scope(|sc| {
        for _ in 0..threads {
            sc.spawn(|| loop {
                let Some(mut p) = queue.lock().unwrap().pop() else { break };
                set_blob_ptrs(p.call, &mut p.params, &p.blobs);
                let t1 = Instant::now();
                let st = unsafe { m4dxbridge::REAL[p.call as usize](p.params.as_mut_ptr() as *mut _) };
                lat.lock().unwrap().push(t1.elapsed().as_secs_f64() * 1e3);
                let h = u64_at(&p.params, handle_fields(p.call).1[0]);
                if st != 0 || h == 0 {
                    failed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                } else {
                    made.lock().unwrap().push(h);
                }
            });
        }
    });
    let wall = t.elapsed().as_secs_f64();
    // Per-call latency (what a thread creating one PSO waits) and, with M4DX_PSO_DEFER, the time until
    // every deferred compile has finished (first uses, in creation order, on this thread).
    let mut lat = lat.into_inner().unwrap();
    lat.sort_by(|a, b| a.total_cmp(b));
    let pct = |q: f64| lat.get(((lat.len() as f64 - 1.0) * q).round() as usize).copied().unwrap_or(0.0);
    let (mut waited, mut first_use_max) = (0.0f64, 0.0f64);
    for &h in made.lock().unwrap().iter() {
        let t1 = Instant::now();
        match unsafe { handles::get(h) } {
            Some(Object::Pipeline(p)) => {
                let _ = p.state.get();
            }
            Some(Object::ComputePipeline(p)) => {
                let _ = p.state.get();
            }
            _ => {}
        }
        let w = t1.elapsed().as_secs_f64() * 1e3;
        waited += w;
        first_use_max = first_use_max.max(w);
    }
    let ready = t.elapsed().as_secs_f64();
    eprintln!(
        "m4dx-replay: pso-bench call_ms p50={:.3} p90={:.3} p99={:.3} max={:.3} sum={:.1}; ready_s={ready:.3} first_use_wait_ms sum={waited:.1} max={first_use_max:.3}",
        pct(0.5),
        pct(0.9),
        pct(0.99),
        pct(1.0),
        lat.iter().sum::<f64>()
    );
    let t = Instant::now();
    m4dxbridge::pso_cache::wait_stores();
    eprintln!("m4dx-replay: pso-bench archive stores drained in {:.3} s", t.elapsed().as_secs_f64());
    m4dxbridge::stats::flush();
    for &h in &made.into_inner().unwrap() {
        unsafe { handles::release(h) };
    }
    (n - failed.load(std::sync::atomic::Ordering::Relaxed), failed.into_inner(), wall)
}
static TIMES: Mutex<Timing> = Mutex::new(Vec::new());

struct Region {
    ptr: *mut u8,
    len: usize,
    /// Contents as the capture saw them (addresses and IDs not rewritten).
    shadow: Vec<u8>,
    /// 0 plain memory, 1 CBV/SRV/UAV descriptor heap, 2 sampler descriptor heap.
    desc: u8,
    _alias: Option<Mtl<ProtocolObject<dyn MTLBuffer>>>,
}

struct PendingPipe {
    call: u32,
    params: Vec<u8>,
    blobs: Vec<Vec<u8>>,
}

#[derive(Default)]
struct Stats {
    unknown_handles: u64,
    unknown_vas: u64,
    indirect_patches: u64,
    pipelines_lazy: u64,
    pipeline_secs: f64,
    failed_calls: u64,
}

struct Replay {
    /// Wire version the capture was made with.
    wire: u32,
    /// Live handle map, old -> new.
    cur: HashMap<u64, u64>,
    /// Pipelines created before the window, made on first use: old handle -> params.
    pend: HashMap<u64, PendingPipe>,
    /// Record seq -> new handle of the object it created.
    by_seq: HashMap<u64, u64>,
    /// Old GPU VA ranges: start -> (len, new start).
    va: BTreeMap<u64, (u64, u64)>,
    rid: HashMap<u64, u64>,
    sid: HashMap<u64, u64>,
    regions: HashMap<u64, Region>,
    /// Old VA start of a CPU region -> (len, seq), to find descriptor heaps.
    region_va: BTreeMap<u64, (u64, u64)>,
    /// Aliases over private heaps being restored, by seq.
    aliases: HashMap<u64, Retained<ProtocolObject<dyn MTLBuffer>>>,
    rootsigs: Vec<u64>,
    queues: Vec<u64>,
    host_mem: Vec<(*mut u8, usize)>,
    stager: Option<Stager>,
    /// --dealias-rt: the textures made committed, with the heap and offset they were placed at.
    #[allow(clippy::type_complexity)]
    dealiased: Vec<(std::sync::Weak<m4dxbridge::device::Texture>, std::sync::Weak<m4dxbridge::device::Heap>, u64, m4dxbridge::device::TexShape)>,
    in_window: bool,
    frame: u64,
    frame_t0: Instant,
    frame_excluded: f64,
    frame_cpu: Vec<f64>,
    /// Time inside unix calls this frame (pipeline creation and fence waits excluded), and inside
    /// LIST_ENCODE alone: the unix side's own CPU cost, without the replayer's or the GPU's.
    frame_bridge: (f64, f64),
    frame_bridge_all: Vec<(f64, f64)>,
    /// Window totals per call id: (calls, seconds).
    call_secs: Vec<(u64, f64)>,
    out: PathBuf,
    images: bool,
    stats: Stats,
    warned: HashMap<&'static str, u64>,
}

fn warn(r: &mut Replay, what: &'static str, detail: String) {
    let n = r.warned.entry(what).or_insert(0);
    *n += 1;
    if *n <= 5 {
        eprintln!("m4dx-replay: {what}: {detail}");
    }
}

impl Replay {
    fn h(&mut self, old: u64) -> u64 {
        if old == 0 {
            return 0;
        }
        if let Some(&n) = self.cur.get(&old) {
            return n;
        }
        if let Some(p) = self.pend.remove(&old) {
            let t = Instant::now();
            let n = self.create_pipeline(p);
            let dt = t.elapsed().as_secs_f64();
            self.stats.pipeline_secs += dt;
            self.frame_excluded += dt;
            self.stats.pipelines_lazy += 1;
            if n != 0 {
                self.cur.insert(old, n);
            }
            return n;
        }
        self.stats.unknown_handles += 1;
        warn(self, "unknown handle", format!("{old:#x}"));
        0
    }

    /// Adds a unix call's time to the frame's bridge_ms (and encode_ms for LIST_ENCODE).
    fn bridge_time(&mut self, call: u32, dt: f64) {
        if !self.in_window {
            return;
        }
        self.frame_bridge.0 += dt;
        if call == M4DX_CALL_LIST_ENCODE {
            self.frame_bridge.1 += dt;
        }
        let c = &mut self.call_secs[call as usize];
        c.0 += 1;
        c.1 += dt;
    }

    fn create_pipeline(&mut self, mut p: PendingPipe) -> u64 {
        set_blob_ptrs(p.call, &mut p.params, &p.blobs);
        let st = unsafe { m4dxbridge::REAL[p.call as usize](p.params.as_mut_ptr() as *mut _) };
        let (_, outs) = handle_fields(p.call);
        let n = u64_at(&p.params, outs[0]);
        if st != 0 || n == 0 {
            self.stats.failed_calls += 1;
            warn(self, "pipeline creation failed", format!("status {st:#x}"));
            return 0;
        }
        n
    }

    fn tva(&mut self, va: u64) -> u64 {
        if va == 0 {
            return 0;
        }
        if let Some((&start, &(len, new))) = self.va.range(..=va).next_back() {
            if va < start + len {
                return new + (va - start);
            }
        }
        self.stats.unknown_vas += 1;
        warn(self, "unknown GPU address", format!("{va:#x}"));
        va
    }

    fn add_va(&mut self, old: u64, len: u64, new: u64) {
        if old == 0 || len == 0 {
            return;
        }
        let stale: Vec<u64> = self.va.range(..old + len).filter(|(s, (l, _))| **s + *l > old).map(|(s, _)| *s).collect();
        for s in stale {
            self.va.remove(&s);
        }
        self.va.insert(old, (len, new));
    }

    fn translate_desc(&mut self, kind: u8, e: &[u8]) -> [u8; 24] {
        let (va, tid, md) = (u64_at(e, 0), u64_at(e, 8), u64_at(e, 16));
        let (va, tid) = if kind == 1 {
            let va = if va != 0 { self.tva(va) } else { 0 };
            let tid = if tid != 0 { self.rid.get(&tid).copied().unwrap_or(tid) } else { 0 };
            (va, tid)
        } else {
            (self.sid.get(&va).copied().unwrap_or(va), tid)
        };
        let mut o = [0u8; 24];
        o[0..8].copy_from_slice(&va.to_le_bytes());
        o[8..16].copy_from_slice(&tid.to_le_bytes());
        o[16..24].copy_from_slice(&md.to_le_bytes());
        o
    }

    /// Writes captured bytes into a CPU region (rewriting descriptors in descriptor heaps).
    fn region_write(&mut self, seq: u64, off: usize, bytes: &[u8]) {
        let Some(r) = self.regions.get_mut(&seq) else {
            warn(self, "write to unknown region", format!("seq {seq}"));
            return;
        };
        let end = (off + bytes.len()).min(r.len);
        if off >= end {
            return;
        }
        r.shadow[off..end].copy_from_slice(&bytes[..end - off]);
        if r.desc == 0 {
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), r.ptr.add(off), end - off) };
            return;
        }
        self.translate_region(seq, off, end);
    }

    fn translate_region(&mut self, seq: u64, off: usize, end: usize) {
        let (kind, ptr, len, src) = {
            let r = &self.regions[&seq];
            let e0 = off / 24 * 24;
            let e1 = (end.div_ceil(24) * 24).min(r.len / 24 * 24);
            (r.desc, r.ptr, r.len, r.shadow[e0..e1].to_vec())
        };
        let e0 = off / 24 * 24;
        let _ = len;
        for (i, e) in src.chunks_exact(24).enumerate() {
            let t = self.translate_desc(kind, e);
            unsafe { std::ptr::copy_nonoverlapping(t.as_ptr(), ptr.add(e0 + i * 24), 24) };
        }
    }

    /// SetDescriptorHeaps: the region holding `va` is a descriptor heap of `kind` from now on.
    fn mark_desc(&mut self, va: u64, kind: u8) {
        if va == 0 {
            return;
        }
        let Some((&start, &(len, seq))) = self.region_va.range(..=va).next_back() else { return };
        if va >= start + len {
            return;
        }
        let Some(r) = self.regions.get_mut(&seq) else { return };
        if r.desc == kind {
            return;
        }
        r.desc = kind;
        let n = r.len;
        self.translate_region(seq, 0, n);
    }

    fn add_region(&mut self, seq: u64, ptr: *mut u8, len: usize, old_va: u64, alias: Option<Retained<ProtocolObject<dyn MTLBuffer>>>) {
        self.regions.insert(seq, Region { ptr, len, shadow: vec![0; len], desc: 0, _alias: alias.map(Mtl) });
        if old_va != 0 {
            self.region_va.insert(old_va, (len as u64, seq));
        }
    }

    /// Rewrites handles, GPU addresses and resource IDs in a recorded command stream.
    fn patch_stream(&mut self, s: &mut [u8]) {
        let mut pos = 0usize;
        while pos + 8 <= s.len() {
            let hdr: m4dx_cmd_header = rd(&s[pos..]);
            let size = hdr.size as usize;
            if size < 8 || pos + size > s.len() {
                warn(self, "corrupt stream", format!("at {pos}"));
                return;
            }
            let rec = &mut s[pos..pos + size];
            macro_rules! hf {
                ($off:expr) => {{
                    let o = $off;
                    if o + 8 <= rec.len() {
                        let v = self.h(u64_at(rec, o));
                        set_u64(rec, o, v);
                    }
                }};
            }
            macro_rules! vf {
                ($off:expr) => {{
                    let o = $off;
                    if o + 8 <= rec.len() {
                        let v = self.tva(u64_at(rec, o));
                        set_u64(rec, o, v);
                    }
                }};
            }
            match hdr.op as u32 {
                M4DX_OP_BARRIER => {
                    let o = offset_of!(m4dx_cmd_barrier, texture);
                    let v = u64_at(rec, o);
                    // Only a key for hazard tracking; unknown resources are fine.
                    let n = self.cur.get(&v).copied().unwrap_or(0);
                    set_u64(rec, o, n);
                    // --uav-barriers: a capture from before #184 recorded UAV and aliasing barriers alike
                    // as texture 0 with no states; send them as the PE side does now for UAV barriers
                    // (both states UNORDERED_ACCESS). Aliasing barriers become UAV barriers too, so
                    // this approximates a current capture; check images against a run without it.
                    let sb = offset_of!(m4dx_cmd_barrier, state_before);
                    if UAV_BARRIERS.get().copied().unwrap_or(false) && n == 0 && sb + 8 <= rec.len() && u64_at(rec, sb) == 0 {
                        set_u64(rec, sb, 0x8 | 0x8 << 32);
                    }
                }
                M4DX_OP_DISCARD => {
                    // A hint for load actions; an unknown resource becomes 0 (ignored).
                    let o = offset_of!(m4dx_cmd_discard, texture);
                    let n = self.cur.get(&u64_at(rec, o)).copied().unwrap_or(0);
                    set_u64(rec, o, n);
                }
                M4DX_OP_UPSCALE => {
                    // exposure (and only it) may be 0: h() keeps 0.
                    hf!(offset_of!(m4dx_cmd_upscale, color));
                    hf!(offset_of!(m4dx_cmd_upscale, depth));
                    hf!(offset_of!(m4dx_cmd_upscale, motion));
                    hf!(offset_of!(m4dx_cmd_upscale, output));
                    hf!(offset_of!(m4dx_cmd_upscale, exposure));
                }
                M4DX_OP_CLEAR_RTV => hf!(offset_of!(m4dx_cmd_clear_rtv, texture)),
                M4DX_OP_CLEAR_DSV => hf!(offset_of!(m4dx_cmd_clear_dsv, texture)),
                M4DX_OP_SET_PIPELINE => hf!(offset_of!(m4dx_cmd_set_handle, handle)),
                M4DX_OP_SET_ROOT_SIGNATURE => hf!(offset_of!(m4dx_cmd_root_handle, handle)),
                M4DX_OP_SET_RENDER_TARGETS => {
                    let base = offset_of!(m4dx_cmd_set_render_targets, rt);
                    for i in 0..8 {
                        hf!(base + i * size_of::<m4dx_rt_view>());
                    }
                    hf!(offset_of!(m4dx_cmd_set_render_targets, depth));
                }
                M4DX_OP_SET_VERTEX_BUFFERS => {
                    let c: m4dx_cmd_set_vertex_buffers = read_partial(rec);
                    let base = offset_of!(m4dx_cmd_set_vertex_buffers, vb);
                    for i in 0..(c.count as usize).min(32) {
                        vf!(base + i * size_of::<m4dx_vertex_buffer_view>());
                    }
                }
                M4DX_OP_SET_DESCRIPTOR_HEAPS => {
                    let c: m4dx_cmd_descriptor_heaps = rd(rec);
                    self.mark_desc(c.resource_heap_va, 1);
                    self.mark_desc(c.sampler_heap_va, 2);
                    vf!(offset_of!(m4dx_cmd_descriptor_heaps, resource_heap_va));
                    vf!(offset_of!(m4dx_cmd_descriptor_heaps, sampler_heap_va));
                }
                M4DX_OP_SET_ROOT_TABLE | M4DX_OP_SET_ROOT_DESCRIPTOR => vf!(offset_of!(m4dx_cmd_root_address, gpu_va)),
                M4DX_OP_SET_INDEX_BUFFER => vf!(offset_of!(m4dx_cmd_set_index_buffer, gpu_va)),
                M4DX_OP_COPY_BUFFER => {
                    hf!(offset_of!(m4dx_cmd_copy_buffer, dst));
                    hf!(offset_of!(m4dx_cmd_copy_buffer, src));
                    // Before v31 the PE side didn't mark ResolveQueryData copies into READBACK heaps
                    // (M4DX_CMD_READBACK_DST). Approximation for those captures: a CPU-visible
                    // destination that isn't a host heap (CUSTOM write-back heaps look the same).
                    if self.wire < 31 && hdr.flags as u32 & M4DX_CMD_UNPREDICATED != 0 {
                        let dst = u64_at(rec, offset_of!(m4dx_cmd_copy_buffer, dst));
                        if let Some(b) = unsafe { handles::buffer(dst) } {
                            if b.mtl.storageMode() == objc2_metal::MTLStorageMode::Shared && !b.host {
                                let f = (hdr.flags as u32 | M4DX_CMD_READBACK_DST) as u16;
                                rec[2..4].copy_from_slice(&f.to_le_bytes());
                            }
                        }
                    }
                }
                M4DX_OP_COPY_BUFFER_TO_TEXTURE | M4DX_OP_COPY_TEXTURE_TO_BUFFER => {
                    hf!(offset_of!(m4dx_cmd_copy_buffer_to_texture, src));
                    hf!(offset_of!(m4dx_cmd_copy_buffer_to_texture, dst));
                }
                M4DX_OP_COPY_TEXTURE => {
                    hf!(offset_of!(m4dx_cmd_copy_texture, src));
                    hf!(offset_of!(m4dx_cmd_copy_texture, dst));
                }
                M4DX_OP_WRITE_QUERY => hf!(offset_of!(m4dx_cmd_write_query, buffer)),
                M4DX_OP_EXECUTE_INDIRECT => {
                    hf!(offset_of!(m4dx_cmd_execute_indirect, args));
                    hf!(offset_of!(m4dx_cmd_execute_indirect, count_buffer));
                    let c: m4dx_cmd_execute_indirect = read_partial(rec);
                    if c.npatch > 0 {
                        self.stats.indirect_patches += 1;
                    }
                }
                M4DX_OP_CLEAR_UAV => {
                    hf!(offset_of!(m4dx_cmd_clear_uav, texture));
                    let o = offset_of!(m4dx_cmd_clear_uav, view_id);
                    let v = u64_at(rec, o);
                    if v != 0 {
                        let n = self.rid.get(&v).copied().unwrap_or(v);
                        set_u64(rec, o, n);
                    }
                    let c: m4dx_cmd_clear_uav = rd(rec);
                    if c.texture == 0 && c.buffer_va != 0 {
                        vf!(offset_of!(m4dx_cmd_clear_uav, buffer_va));
                    }
                }
                M4DX_OP_RESOLVE => {
                    hf!(offset_of!(m4dx_cmd_resolve, src));
                    hf!(offset_of!(m4dx_cmd_resolve, dst));
                }
                M4DX_OP_WRITE_IMMEDIATE => vf!(offset_of!(m4dx_cmd_write_immediate, gpu_va)),
                M4DX_OP_SET_PREDICATION => hf!(offset_of!(m4dx_cmd_set_predication, buffer)),
                M4DX_OP_SO_SET_TARGETS => {
                    let c: m4dx_cmd_so_targets = read_partial(rec);
                    let base = offset_of!(m4dx_cmd_so_targets, views);
                    for i in 0..(c.count as usize).min(4) {
                        let o = base + i * size_of::<m4dx_so_view>();
                        vf!(o + offset_of!(m4dx_so_view, buffer_va));
                        vf!(o + offset_of!(m4dx_so_view, filled_size_va));
                    }
                }
                _ => {}
            }
            pos += size;
        }
    }
}

fn read_partial<T: Copy + Default>(rec: &[u8]) -> T {
    let mut v = T::default();
    let n = rec.len().min(size_of::<T>());
    unsafe { std::ptr::copy_nonoverlapping(rec.as_ptr(), &mut v as *mut T as *mut u8, n) };
    v
}

/// Points a call's pointer fields at the recorded blobs.
fn set_blob_ptrs(call: u32, params: &mut [u8], blobs: &[Vec<u8>]) {
    let fields = blob_fields(call, params, usize::MAX);
    for (i, (off, _)) in fields.iter().enumerate() {
        let p = blobs.get(i).filter(|b| !b.is_empty()).map_or(0, |b| b.as_ptr() as u64);
        set_u64(params, *off, p);
    }
}

struct Rd<R: Read> {
    r: R,
}
impl<R: Read> Rd<R> {
    fn u32(&mut self) -> std::io::Result<u32> {
        let mut b = [0u8; 4];
        self.r.read_exact(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }
    fn u64(&mut self) -> std::io::Result<u64> {
        let mut b = [0u8; 8];
        self.r.read_exact(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }
    fn bytes(&mut self, n: usize) -> std::io::Result<Vec<u8>> {
        let mut v = vec![0u8; n];
        self.r.read_exact(&mut v)?;
        Ok(v)
    }
}

fn parse_call(p: &[u8]) -> (u64, u32, u64, Vec<u8>, Vec<Vec<u8>>) {
    let seq = u64_at(p, 0);
    let status = u32::from_le_bytes(p[8..12].try_into().unwrap());
    let nblobs = u32::from_le_bytes(p[12..16].try_into().unwrap()) as usize;
    let extra = u64_at(p, 16);
    let plen = u64_at(p, 24) as usize;
    let params = p[32..32 + plen].to_vec();
    let mut pos = 32 + plen;
    let mut blobs = Vec::with_capacity(nblobs);
    for _ in 0..nblobs {
        let n = u64_at(p, pos) as usize;
        blobs.push(p[pos + 8..pos + 8 + n].to_vec());
        pos += 8 + n;
    }
    (seq, status, extra, params, blobs)
}

impl Replay {
    fn exec_call(&mut self, call: u32, payload: &[u8]) {
        let (seq, status, extra, mut params, mut blobs) = parse_call(payload);
        if status != 0 {
            return;
        }
        let captured = params.clone();
        let (ins, outs) = handle_fields(call);
        // Inputs.
        match call {
            M4DX_CALL_OBJECT_RELEASE | M4DX_CALL_LIST_RELEASE => {
                let old = u64_at(&params, 0);
                if self.pend.remove(&old).is_some() {
                    return;
                }
                let Some(n) = self.cur.remove(&old) else { return };
                // Root signatures stay alive for pipelines made on first use.
                if self.rootsigs.contains(&n) {
                    return;
                }
                set_u64(&mut params, 0, n);
            }
            _ => {
                for &o in &ins {
                    let v = self.h(u64_at(&params, o));
                    set_u64(&mut params, o, v);
                }
            }
        }
        // Pipelines from before the window: made when a stream first uses them.
        if !self.in_window && matches!(call, M4DX_CALL_PIPELINE_CREATE_GRAPHICS | M4DX_CALL_PIPELINE_CREATE_COMPUTE) {
            let old = u64_at(&captured, outs[0]);
            self.cur.remove(&old);
            self.pend.insert(old, PendingPipe { call, params, blobs });
            return;
        }
        let mut keep: Vec<Vec<u8>> = Vec::new();
        match call {
            M4DX_CALL_SWAPCHAIN_PRESENT => {
                let p: m4dx_swapchain_present_params = rd(&params);
                self.present(p.swapchain, p.index);
                return;
            }
            M4DX_CALL_SWAPCHAIN_CREATE => {
                let mut p: m4dx_swapchain_create_params = rd(&params);
                let Some(q) = (unsafe { handles::queue(p.queue) }) else {
                    warn(self, "swapchain without queue", String::new());
                    return;
                };
                // M4DX_STEREO set: captures don't record the PE side's stereo output call (v32), so the
                // replay makes it here, with the back buffer as the eye (research/stereo.md).
                if m4dxbridge::stereo::mode() != m4dxbridge::stereo::Mode::Off && m4dxbridge::stereo::eyes() == 1 {
                    let o = m4dx_stereo_output_params { eyes: 2, hooks: 0, monitor_x: 0, monitor_y: 0, monitor_w: p.width * 2, monitor_h: p.height, eye_w: p.width, pad: 0 };
                    m4dxbridge::stereo::set_output(&o);
                }
                match m4dxbridge::swapchain::Swapchain::create_offscreen(&q, p.width, p.height, p.dxgi_format, p.buffer_count) {
                    Ok(sc) => {
                        for (i, bb) in sc.back_buffers.lock().unwrap().iter().enumerate() {
                            p.back_buffers[i] = handles::into_handle(Object::Texture(bb.clone()));
                        }
                        p.swapchain = handles::into_handle(Object::Swapchain(Arc::new(sc)));
                    }
                    Err(e) => {
                        warn(self, "offscreen swapchain", e.to_string());
                        return;
                    }
                }
                params = unsafe { std::slice::from_raw_parts(&p as *const _ as *const u8, size_of::<m4dx_swapchain_create_params>()) }.to_vec();
                self.map_outputs(call, seq, &captured, &params, &outs);
                return;
            }
            M4DX_CALL_QUEUE_SUBMIT => {
                if blobs.is_empty() {
                    return;
                }
                let lists_raw = blobs.remove(0);
                let mut lists: Vec<m4dx_cmd_list> = lists_raw.chunks_exact(size_of::<m4dx_cmd_list>()).map(rd).collect();
                for (i, l) in lists.iter_mut().enumerate() {
                    let mut s = std::mem::take(&mut blobs[i]);
                    self.patch_stream(&mut s);
                    l.data = if s.is_empty() { 0 } else { s.as_ptr() as u64 };
                    l.size = s.len() as u64;
                    l.enc = if l.enc != 0 { self.cur.get(&l.enc).copied().unwrap_or(0) } else { 0 };
                    keep.push(s);
                }
                let mut p: m4dx_queue_submit_params = rd(&params);
                p.lists = lists.as_ptr() as u64;
                p.count = lists.len() as u32;
                let t = Instant::now();
                let st = unsafe { m4dxbridge::__wine_unix_call_funcs[call as usize](&mut p as *mut _ as *mut _) };
                self.bridge_time(call, t.elapsed().as_secs_f64());
                if st != 0 {
                    self.stats.failed_calls += 1;
                    warn(self, "submit failed", format!("{st:#x}"));
                }
                return;
            }
            M4DX_CALL_LIST_ENCODE => {
                if let Some(b) = blobs.get_mut(0) {
                    let mut s = std::mem::take(b);
                    self.patch_stream(&mut s);
                    *b = s;
                }
                set_blob_ptrs(call, &mut params, &blobs);
            }
            M4DX_CALL_TEXTURE_RW => {
                let p: m4dx_texture_rw_params = rd(&params);
                if p.write == 0 {
                    return;
                }
                set_blob_ptrs(call, &mut params, &blobs);
            }
            M4DX_CALL_HEAP_CREATE => {
                let p: m4dx_heap_create_params = rd(&params);
                if p.host_ptr != 0 {
                    let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
                    unsafe { libc_posix_memalign(&mut ptr, 16384, p.size as usize) };
                    unsafe { std::ptr::write_bytes(ptr as *mut u8, 0, p.size as usize) };
                    self.host_mem.push((ptr as *mut u8, p.size as usize));
                    set_u64(&mut params, offset_of!(m4dx_heap_create_params, host_ptr), ptr as u64);
                }
            }
            M4DX_CALL_FENCE_WAIT => {
                let mut p: m4dx_fence_wait_params = rd(&params);
                p.timeout_ms = p.timeout_ms.min(10_000);
                params = unsafe { std::slice::from_raw_parts(&p as *const _ as *const u8, size_of::<m4dx_fence_wait_params>()) }.to_vec();
            }
            M4DX_CALL_FENCE_GET => {
                // The app saw this value (and may have reused memory because of it): wait for it here too.
                let p: m4dx_fence_get_params = rd(&params);
                let c: m4dx_fence_get_params = rd(&captured);
                if let Some(f) = unsafe { handles::fence(p.fence) } {
                    if !f.event().waitUntilSignaledValue_timeoutMS(c.value, 10_000) {
                        warn(self, "fence value never reached", format!("{}", c.value));
                    }
                }
                return;
            }
            _ => set_blob_ptrs(call, &mut params, &blobs),
        }
        let mut dealias = None;
        if call == M4DX_CALL_TEXTURE_CREATE && DEALIAS.get().copied().unwrap_or(false) {
            let mut p: m4dx_texture_create_params = rd(&params);
            let colour = p.flags & (M4DX_TEXTURE_RENDER_TARGET | M4DX_TEXTURE_UNORDERED) != 0 && p.flags & M4DX_TEXTURE_DEPTH_STENCIL == 0;
            // Fully typed depth textures may lose PFV too (M4DX_TEX_USAGE_NARROW=1).
            let typed_depth = p.flags & M4DX_TEXTURE_DEPTH_STENCIL != 0 && !m4dxbridge::formats::is_typeless(p.dxgi_format);
            if p.heap != 0 && (colour || typed_depth) {
                let shape = m4dxbridge::device::TexShape {
                    dimension: if p.dimension == 0 { 3 } else { p.dimension },
                    width: p.width,
                    height: p.height,
                    depth_or_array: p.array_size,
                    mips: p.mip_levels,
                    samples: p.sample_count,
                    dxgi_format: p.dxgi_format,
                    flags: p.flags,
                };
                dealias = Some((p.heap, p.heap_offset, shape));
                p.heap = 0;
                p.heap_offset = 0;
                params = unsafe { std::slice::from_raw_parts(&p as *const _ as *const u8, size_of::<m4dx_texture_create_params>()) }.to_vec();
            }
        }
        let t = Instant::now();
        // Through the unix call table (lib.rs entry), as in Wine: M4DX_IDLE_PROBE stamps each call there.
        let st = unsafe { m4dxbridge::__wine_unix_call_funcs[call as usize](params.as_mut_ptr() as *mut _) };
        let dt = t.elapsed().as_secs_f64();
        if matches!(call, M4DX_CALL_PIPELINE_CREATE_GRAPHICS | M4DX_CALL_PIPELINE_CREATE_COMPUTE) {
            self.stats.pipeline_secs += dt;
            self.frame_excluded += dt;
        } else if call != M4DX_CALL_FENCE_WAIT {
            self.bridge_time(call, dt);
        }
        drop(keep);
        if st != 0 && call != M4DX_CALL_FENCE_WAIT {
            self.stats.failed_calls += 1;
            warn(self, "call failed", format!("call {call} status {st:#x}"));
            return;
        }
        if call == M4DX_CALL_OBJECT_RELEASE {
            return;
        }
        if let Some((heap, off, shape)) = dealias {
            let (t, h) = unsafe { (handles::texture(rd::<m4dx_texture_create_params>(&params).texture), handles::heap(heap)) };
            if let (false, Some(t), Some(h)) = (self.in_window, t, h) {
                self.dealiased.push((Arc::downgrade(&t), Arc::downgrade(&h), off, shape));
            }
        }
        self.map_outputs(call, seq, &captured, &params, &outs);
        // Address and resource-ID maps, CPU regions.
        match call {
            M4DX_CALL_ROOTSIG_CREATE => {
                let p: m4dx_rootsig_create_params = rd(&params);
                self.rootsigs.push(p.rootsig);
            }
            M4DX_CALL_QUEUE_CREATE => {
                let p: m4dx_queue_create_params = rd(&params);
                self.queues.push(p.queue);
            }
            M4DX_CALL_TEXTURE_CREATE => {
                let (o, n): (m4dx_texture_create_params, m4dx_texture_create_params) = (rd(&captured), rd(&params));
                self.rid.insert(o.resource_id, n.resource_id);
            }
            M4DX_CALL_VIEW_CREATE => {
                let (o, n): (m4dx_view_create_params, m4dx_view_create_params) = (rd(&captured), rd(&params));
                self.rid.insert(o.resource_id, n.resource_id);
            }
            M4DX_CALL_BUFFER_VIEW_CREATE => {
                let (o, n): (m4dx_buffer_view_create_params, m4dx_buffer_view_create_params) = (rd(&captured), rd(&params));
                self.rid.insert(o.resource_id, n.resource_id);
                if o.pad_elements != n.pad_elements {
                    warn(self, "buffer view alignment differs", format!("{} vs {}", o.pad_elements, n.pad_elements));
                }
            }
            M4DX_CALL_SAMPLER_CREATE => {
                let (o, n): (m4dx_sampler_create_params, m4dx_sampler_create_params) = (rd(&captured), rd(&params));
                self.sid.insert(o.resource_id, n.resource_id);
            }
            M4DX_CALL_HEAP_CREATE => {
                let n: m4dx_heap_create_params = rd(&params);
                if let Some(h) = unsafe { handles::heap(n.out_heap) } {
                    if h.host != 0 {
                        self.add_region(seq, h.host as *mut u8, h.size as usize, 0, None);
                    } else {
                        self.add_va(extra, h.size, h.va);
                        if h.kind != M4DX_HEAP_DEFAULT {
                            if let Some(a) = heap_alias(&h) {
                                let ptr = a.contents().as_ptr() as *mut u8;
                                self.add_region(seq, ptr, h.size as usize, extra, Some(a));
                            }
                        }
                    }
                }
            }
            M4DX_CALL_BUFFER_CREATE => {
                let (o, n): (m4dx_buffer_create_params, m4dx_buffer_create_params) = (rd(&captured), rd(&params));
                let host = n.placed_heap != 0 && unsafe { handles::heap(n.placed_heap) }.is_some_and(|h| h.host != 0);
                if n.placed_heap == 0 || host {
                    let len = unsafe { handles::buffer(n.buffer) }.map_or(o.size, |b| b.mtl.length() as u64);
                    self.add_va(o.gpu_va, len, n.gpu_va);
                }
                if n.placed_heap == 0 && n.heap != M4DX_HEAP_DEFAULT {
                    if let Some(b) = unsafe { handles::buffer(n.buffer) } {
                        self.add_region(seq, b.cpu_ptr as *mut u8, b.mtl.length(), o.gpu_va, None);
                    }
                }
            }
            _ => {}
        }
    }

    fn map_outputs(&mut self, call: u32, seq: u64, captured: &[u8], params: &[u8], outs: &[usize]) {
        let mut first = 0;
        for (i, &o) in outs.iter().enumerate() {
            let (old, new) = (u64_at(captured, o), u64_at(params, o));
            if old == 0 {
                continue;
            }
            if new == 0 {
                if !(call == M4DX_CALL_LIST_ENCODE) {
                    warn(self, "object not recreated", format!("call {call}"));
                }
                self.cur.remove(&old);
                continue;
            }
            self.pend.remove(&old);
            self.cur.insert(old, new);
            if i == 0 {
                first = new;
            }
        }
        if first != 0 {
            self.by_seq.insert(seq, first);
        }
    }

    fn present(&mut self, swapchain: u64, index: u32) {
        let Some(sc) = (unsafe { handles::swapchain(swapchain) }) else {
            warn(self, "present without swapchain", String::new());
            return;
        };
        let t_img = Instant::now();
        // Every queue idle: frames don't overlap, which keeps the replay deterministic.
        for &q in &self.queues {
            if let Some(q) = unsafe { handles::queue(q) } {
                let st = q.lock();
                q.wait_idle(&st);
            }
        }
        // M4DX_STEREO=reproject: the offscreen swapchain doesn't compose, but the UI cut's frame analysis (and the
        // near scan, M4DX_STEREO_NEAR_SCAN) still runs once per present.
        if m4dxbridge::stereo::mode() == m4dxbridge::stereo::Mode::Reproject {
            let _ = m4dxbridge::stereo_cut::end_frame(&sc.back_buffers.lock().unwrap());
        }
        let cpu = self.frame_t0.elapsed().as_secs_f64() - self.frame_excluded;
        self.frame_cpu.push(cpu);
        self.frame_bridge_all.push(std::mem::take(&mut self.frame_bridge));
        if self.images {
            if let Some((w, h, px)) = read_back_buffer(&sc, index) {
                let path = self.out.join(format!("frame_{:03}.png", self.frame));
                if let Err(e) = write_png(&path, w, h, &px) {
                    eprintln!("m4dx-replay: {}: {e}", path.display());
                }
            }
            // M4DX_STEREO=sbs: the right eye too.
            let twin = sc.back_buffers.lock().unwrap().get(index as usize).cloned().and_then(|bb| m4dxbridge::stereo_sbs::twin_of(&bb));
            if let Some(t) = twin {
                if let Some(px) = sc.queue.device.debug_read_image(&t) {
                    let px: Vec<u8> = px.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2], 255]).collect();
                    let path = self.out.join(format!("frame_{:03}_r.png", self.frame));
                    if let Err(e) = write_png(&path, t.width, t.height, &px) {
                        eprintln!("m4dx-replay: {}: {e}", path.display());
                    }
                }
            }
        }
        let _ = t_img;
        self.frame += 1;
        if self.frame == 5 {
            // M4DX_STATS: report the cold first frames apart; the final report covers frames 5 to the end.
            m4dxbridge::stats::flush();
        }
        m4dxbridge::queue::COMMIT_TAG.store(self.frame, std::sync::atomic::Ordering::Relaxed);
        m4dxbridge::ab::on_present(); // M4DX_AB: blocks over the replayed frames (every queue is idle here)
        self.frame_t0 = Instant::now();
        self.frame_excluded = 0.0;
    }

    fn stager(&mut self) -> &mut Stager {
        if self.stager.is_none() {
            let dev = self.queues.first().and_then(|&q| unsafe { handles::queue(q) }).map(|q| q.device.clone()).expect("a queue before contents");
            self.stager = Some(Stager::new(&dev).expect("staging buffer"));
        }
        self.stager.as_mut().unwrap()
    }

    /// Copies `bytes` to the GPU object at `dst_off` through staging (`enc` encodes the copy from staging offset).
    fn stage(&mut self, bytes: &[u8], enc: impl FnOnce(&ProtocolObject<dyn MTL4ComputeCommandEncoder>, &ProtocolObject<dyn MTLBuffer>, usize)) {
        let sg = self.stager();
        if sg.used + bytes.len() > STAGING {
            sg.flush();
            sg.used = 0;
        }
        let at = sg.used;
        sg.bytes(at, bytes.len()).copy_from_slice(bytes);
        let staging = sg.staging.clone();
        enc(sg.encoder(), &staging, at);
        sg.used += bytes.len().next_multiple_of(256);
    }

    /// --dealias-rt: the window-start contents of the textures made committed, from their heaps.
    fn dealias_contents(&mut self) {
        let list = std::mem::take(&mut self.dealiased);
        let mut keep = Vec::new();
        let (mut n, mut missing) = (0, 0);
        for (tex, heap, off, shape) in list {
            let (Some(t), Some(h)) = (tex.upgrade(), heap.upgrade()) else {
                missing += 1; // released before the window
                continue;
            };
            let (Some((desc, ..)), Some(hm)) = (shape.descriptor(), h.mtl.as_ref()) else { continue };
            desc.setUsage(desc.usage() | MTLTextureUsage::PixelFormatView); // the capturing build's layout
            desc.setStorageMode(hm.storageMode());
            desc.setCpuCacheMode(hm.cpuCacheMode());
            let Some(a) = (unsafe { hm.newTextureWithDescriptor_offset(&desc, (off + h.pad) as usize) }) else { continue };
            let sg = self.stager();
            unsafe { sg.encoder().copyFromTexture_toTexture(&a, &t.mtl) };
            keep.push(a);
            n += 1;
        }
        if let Some(sg) = self.stager.as_mut() {
            sg.flush();
            sg.used = 0;
        }
        eprintln!("m4dx-replay: --dealias-rt: {n} placed RT/UAV/typed-DS textures made committed, contents copied ({missing} released before the window)");
    }

    fn snap(&mut self, kind: u32, p: &[u8]) {
        let (seq, off) = (u64_at(p, 0), u64_at(p, 8) as usize);
        let bytes = &p[16..];
        if self.regions.contains_key(&seq) {
            self.region_write(seq, off, bytes);
            return;
        }
        if kind != M4DX_HEAP_DEFAULT {
            return;
        }
        let Some(&h) = self.by_seq.get(&seq) else {
            warn(self, "contents of an unknown object", format!("seq {seq}"));
            return;
        };
        let dst: Retained<ProtocolObject<dyn MTLBuffer>> = match unsafe { handles::get(h) } {
            Some(Object::Heap(hp)) => {
                if let Some(a) = self.aliases.get(&seq) {
                    a.clone()
                } else {
                    let Some(a) = heap_alias(hp) else { return };
                    self.aliases.insert(seq, a.clone());
                    a
                }
            }
            Some(Object::Buffer(b)) => b.mtl.0.clone(),
            _ => return,
        };
        for (i, chunk) in bytes.chunks(STAGING).enumerate() {
            let o = off + i * STAGING;
            self.stage(chunk, |enc, staging, at| unsafe { enc.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(staging, at, &dst, o, chunk.len()) });
        }
    }

    fn tex(&mut self, p: &[u8]) {
        let hdr: TexHeader = rd(p);
        let bytes = &p[size_of::<TexHeader>()..];
        let Some(&h) = self.by_seq.get(&hdr.seq) else {
            warn(self, "texture contents of an unknown object", format!("seq {}", hdr.seq));
            return;
        };
        let t = match unsafe { handles::get(h) } {
            Some(Object::Texture(t)) if hdr.index == TEX_SELF => t.clone(),
            Some(Object::Swapchain(s)) => match s.back_buffers.lock().unwrap().get(hdr.index as usize) {
                Some(t) => t.clone(),
                None => return,
            },
            _ => return,
        };
        let f = t.mtl.pixelFormat();
        self.stage(bytes, |enc, staging, at| unsafe {
            enc.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin_options(
                staging,
                at,
                hdr.bpr as _,
                hdr.bpi as _,
                MTLSize { width: hdr.w as _, height: hdr.h as _, depth: hdr.d as _ },
                &t.mtl,
                hdr.slice as _,
                hdr.mip as _,
                MTLOrigin { x: 0, y: 0, z: 0 },
                plane_option(f, hdr.plane),
            )
        });
    }
}

unsafe extern "C" {
    #[link_name = "posix_memalign"]
    fn libc_posix_memalign(ptr: *mut *mut std::ffi::c_void, align: usize, size: usize) -> i32;
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: m4dx-replay <capture dir> <out dir> [--no-images]");
        std::process::exit(2);
    }
    if m4dxbridge::capture::on() {
        eprintln!("m4dx-replay: unset M4DX_CAPTURE");
        std::process::exit(2);
    }
    let cap = PathBuf::from(&args[1]);
    let out = PathBuf::from(&args[2]);
    let images = !args.iter().any(|a| a == "--no-images");
    let bench = args.iter().position(|a| a == "--pso-bench").and_then(|i| args.get(i + 1)).map(|v| {
        let mut it = v.split(':');
        let t = it.next().and_then(|x| x.parse().ok()).unwrap_or(1usize).max(1);
        let l = it.next().and_then(|x| x.parse().ok()).unwrap_or(usize::MAX);
        (t, l)
    });
    let _ = PSO_BENCH.set(bench);
    let _ = UAV_BARRIERS.set(args.iter().any(|a| a == "--uav-barriers"));
    let dealias = args.iter().any(|a| a == "--dealias-rt");
    let _ = DEALIAS.set(dealias);
    // A capture bakes in the capturing build's texture placements. The captures made before
    // M4DX_TEX_USAGE_NARROW=1 became the default (hzd3, hzd4) have PixelFormatView on every texture, and a
    // narrowed texture is larger, so at level 1 it would sit over its neighbours (research/tex_compression.md).
    // Without --dealias-rt the replay keeps level 0 unless the variable is set; a capture made at level 1 then
    // replays with PFV textures, which fit its placements (never larger).
    if !dealias && std::env::var_os("M4DX_TEX_USAGE_NARROW").is_none() {
        // SAFETY: single-threaded here, before anything reads the environment.
        unsafe { std::env::set_var("M4DX_TEX_USAGE_NARROW", "0") };
        eprintln!("m4dx-replay: M4DX_TEX_USAGE_NARROW=0 (the capture's texture layout); set it, with --dealias-rt, to replay narrowed textures");
    }
    // M4DX_RT_COMPRESS is on by default in the layer, but a replay learns a profile and would compress on its
    // next run, changing A/B arms between rounds. The replay keeps it off unless the variable is set.
    if std::env::var_os("M4DX_RT_COMPRESS").is_none() {
        // SAFETY: single-threaded here, before anything reads the environment.
        unsafe { std::env::set_var("M4DX_RT_COMPRESS", "0") };
    }
    // M4DX_RT_COMPRESS (rtc.rs) creates RT+UAV textures in the larger compressed layout, which doesn't fit a
    // capture's placements unless the capture was made with it.
    if !dealias && std::env::var("M4DX_RT_COMPRESS").is_ok_and(|v| !v.is_empty() && v != "0") {
        eprintln!("m4dx-replay: M4DX_RT_COMPRESS without --dealias-rt: compressed placed textures may overlap their neighbours (fine only for captures made with the flag)");
    }
    std::fs::create_dir_all(&out).expect("out dir");
    if let Err(e) = run(&cap, &out, images) {
        eprintln!("m4dx-replay: {e}");
        std::process::exit(1);
    }
}

fn run(cap: &Path, out: &Path, images: bool) -> std::io::Result<()> {
    let t_total = Instant::now();
    let f = std::fs::File::open(cap.join("capture.bin"))?;
    let mut rd_ = Rd { r: std::io::BufReader::with_capacity(16 << 20, f) };
    let mut magic = [0u8; 8];
    rd_.r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(std::io::Error::other("not a capture file"));
    }
    let wire = rd_.u32()?;
    let _ = rd_.u32()?;
    // Wire v28 changed only the probe params, which captures do not record: v27 captures replay as is.
    // v29 added only unix calls captures do not record. v30 added a stream op (M4DX_OP_DISCARD), with the
    // same number as in the #193 test build that made v29 captures carrying it (hzd4); older captures
    // just have none. v31 added a stream header flag (M4DX_CMD_READBACK_DST), approximated for older
    // captures in patch_stream. v32 added only a unix call captures do not record (M4DX_CALL_STEREO_OUTPUT), v33 two more
    // (M4DX_CALL_OUTPUT_HDR, M4DX_CALL_SWAPCHAIN_COLORSPACE).
    const SAME_CAPTURE_FORMAT_SINCE: u32 = 27;
    if !(SAME_CAPTURE_FORMAT_SINCE..=M4DX_WIRE_VERSION).contains(&wire) {
        eprintln!("m4dx-replay: capture wire version {wire}, this build {M4DX_WIRE_VERSION}: trying anyway");
    }
    let mut r = Replay {
        wire,
        cur: HashMap::new(),
        pend: HashMap::new(),
        by_seq: HashMap::new(),
        va: BTreeMap::new(),
        rid: HashMap::new(),
        sid: HashMap::new(),
        regions: HashMap::new(),
        region_va: BTreeMap::new(),
        aliases: HashMap::new(),
        rootsigs: Vec::new(),
        queues: Vec::new(),
        host_mem: Vec::new(),
        stager: None,
        dealiased: Vec::new(),
        in_window: false,
        frame: 0,
        frame_t0: Instant::now(),
        frame_excluded: 0.0,
        frame_cpu: Vec::new(),
        frame_bridge: (0.0, 0.0),
        frame_bridge_all: Vec::new(),
        call_secs: vec![(0, 0.0); M4DX_CALL_COUNT as usize],
        out: out.to_path_buf(),
        images,
        stats: Stats::default(),
        warned: HashMap::new(),
    };
    let mut t_setup = 0.0;
    let mut t_window = Instant::now();
    loop {
        let kind = match rd_.u32() {
            Ok(k) => k,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        };
        let aux = rd_.u32()?;
        let len = rd_.u64()? as usize;
        let p = rd_.bytes(len)?;
        match kind {
            K_CALL => r.exec_call(aux, &p),
            K_MEM => {
                let (seq, off) = (u64_at(&p, 0), u64_at(&p, 8) as usize);
                r.region_write(seq, off, &p[16..]);
            }
            K_SNAP => r.snap(aux, &p),
            K_TEX => r.tex(&p),
            K_FENCE => {
                let (seq, v) = (u64_at(&p, 0), u64_at(&p, 8));
                if let Some(f) = r.by_seq.get(&seq).and_then(|&h| unsafe { handles::fence(h) }) {
                    f.cpu_signal(v);
                }
            }
            K_BBID => {
                let (seq, i, old) = (u64_at(&p, 0), u64_at(&p, 8) as usize, u64_at(&p, 16));
                if let Some(s) = r.by_seq.get(&seq).and_then(|&h| unsafe { handles::swapchain(h) }) {
                    if let Some(bb) = s.back_buffers.lock().unwrap().get(i) {
                        r.rid.insert(old, bb.mtl.gpuResourceID().to_raw());
                    }
                }
            }
            K_MARK if aux == MARK_WINDOW => {
                if let Some(sg) = r.stager.as_mut() {
                    sg.flush();
                    sg.used = 0;
                }
                if DEALIAS.get().copied().unwrap_or(false) {
                    r.dealias_contents();
                }
                r.aliases.clear();
                t_setup = t_total.elapsed().as_secs_f64();
                if let Some(Some((threads, limit))) = PSO_BENCH.get().copied() {
                    let mut pend: Vec<PendingPipe> = r.pend.drain().map(|(_, p)| p).collect();
                    // Same order every run: by the shaders and other blobs (params hold this run's handles).
                    pend.sort_by(|a, b| (a.call, &a.blobs).cmp(&(b.call, &b.blobs)));
                    pend.truncate(limit);
                    m4dxbridge::stats::flush();
                    let (ok, failed, wall) = pso_bench(pend, threads);
                    eprintln!(
                        "m4dx-replay: pso-bench threads={threads} pipelines={ok} failed={failed} wall_s={wall:.3} per_pipeline_ms={:.3}",
                        wall * 1e3 / ok.max(1) as f64
                    );
                    return Ok(());
                }
                eprintln!(
                    "m4dx-replay: setup {:.2} s ({} objects, {} pipelines deferred, {} CPU regions)",
                    t_setup,
                    r.cur.len(),
                    r.pend.len(),
                    r.regions.len()
                );
                let _ = m4dxbridge::queue::COMMIT_TIMING.set(Box::new(|tag, s, e, n| TIMES.lock().unwrap().push((tag, s, e, n))));
                m4dxbridge::queue::COMMIT_TAG.store(0, std::sync::atomic::Ordering::Relaxed);
                r.in_window = true;
                m4dxbridge::stats::flush();
                r.frame_t0 = Instant::now();
                t_window = Instant::now();
            }
            K_MARK if aux == MARK_END => break,
            _ => {}
        }
    }
    let window_secs = t_window.elapsed().as_secs_f64();
    m4dxbridge::pso_cache::wait_stores();
    m4dxbridge::stats::flush();
    for &q in &r.queues {
        if let Some(q) = unsafe { handles::queue(q) } {
            let st = q.lock();
            q.wait_idle(&st);
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(200)); // commit feedback handlers
    let times = TIMES.lock().unwrap().clone();
    write_timing(out, &times, &r.frame_cpu, &r.frame_bridge_all)?;
    let s = &r.stats;
    let summary = format!(
        "{{\n  \"frames\": {},\n  \"setup_secs\": {:.3},\n  \"window_secs\": {:.3},\n  \"pipelines_on_first_use\": {},\n  \"pipeline_secs\": {:.3},\n  \"unknown_handles\": {},\n  \"unknown_gpu_addresses\": {},\n  \"indirect_with_root_patches\": {},\n  \"failed_calls\": {},\n  \"window_calls\": {{{}}}\n}}\n",
        r.frame, t_setup, window_secs, s.pipelines_lazy, s.pipeline_secs, s.unknown_handles, s.unknown_vas, s.indirect_patches, s.failed_calls,
        r.call_secs.iter().enumerate().filter(|c| c.1.0 > 0).map(|(i, c)| format!("\"{i}\": [{}, {:.4}]", c.0, c.1 * 1e3)).collect::<Vec<_>>().join(", ")
    );
    std::fs::write(out.join("summary.json"), &summary)?;
    eprint!("m4dx-replay: {summary}");
    for (k, n) in &r.warned {
        if *n > 5 {
            eprintln!("m4dx-replay: {k}: {n} times");
        }
    }
    // Leaks the objects on purpose: process exit frees everything faster than releasing in order.
    std::process::exit(0);
}

/// frames.csv: per frame GPU busy time (union of commit intervals), GPU span and CPU time (without pipeline
/// creation on first use). gpu.csv: every commit.
fn write_timing(out: &Path, times: &[(u64, f64, f64, usize)], cpu: &[f64], bridge: &[(f64, f64)]) -> std::io::Result<()> {
    let t0 = times.iter().map(|t| t.1).filter(|&s| s > 0.0).fold(f64::INFINITY, f64::min);
    let mut g = BufWriter::new(std::fs::File::create(out.join("gpu.csv"))?);
    writeln!(g, "frame,commit,cbs,gpu_start_ms,gpu_end_ms,gpu_ms")?;
    let mut by_frame: BTreeMap<u64, Vec<(f64, f64)>> = BTreeMap::new();
    let mut sorted: Vec<_> = times.to_vec();
    sorted.sort_by(|a, b| (a.0, a.1).partial_cmp(&(b.0, b.1)).unwrap());
    let mut idx: HashMap<u64, u32> = HashMap::new();
    for &(frame, s, e, n) in &sorted {
        let i = idx.entry(frame).or_insert(0);
        writeln!(g, "{},{},{},{:.4},{:.4},{:.4}", frame, i, n, (s - t0) * 1e3, (e - t0) * 1e3, (e - s) * 1e3)?;
        *i += 1;
        if s > 0.0 && e >= s {
            by_frame.entry(frame).or_default().push((s, e));
        }
    }
    let mut fcsv = BufWriter::new(std::fs::File::create(out.join("frames.csv"))?);
    writeln!(fcsv, "frame,gpu_busy_ms,gpu_span_ms,commits,cpu_ms,bridge_ms,encode_ms")?;
    for (frame, c) in cpu.iter().enumerate() {
        let mut iv = by_frame.get(&(frame as u64)).cloned().unwrap_or_default();
        iv.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let (mut busy, mut cur): (f64, Option<(f64, f64)>) = (0.0, None);
        for (s, e) in &iv {
            cur = match cur {
                Some((cs, ce)) if *s <= ce => Some((cs, ce.max(*e))),
                Some((cs, ce)) => {
                    busy += ce - cs;
                    Some((*s, *e))
                }
                None => Some((*s, *e)),
            };
        }
        if let Some((cs, ce)) = cur {
            busy += ce - cs;
        }
        let span = if iv.is_empty() { 0.0 } else { iv.iter().map(|x| x.1).fold(0.0, f64::max) - iv[0].0 };
        let b = bridge.get(frame).copied().unwrap_or_default();
        writeln!(fcsv, "{},{:.4},{:.4},{},{:.4},{:.4},{:.4}", frame, busy * 1e3, span * 1e3, iv.len(), c * 1e3, b.0 * 1e3, b.1 * 1e3)?;
    }
    Ok(())
}
