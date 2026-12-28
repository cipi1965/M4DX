// SPDX-License-Identifier: LGPL-3.0-or-later
//! Random valid D3D12 command streams against the synchronisation M4DX encodes for them (queue.rs `Sync`).
//!
//! A program is a list of operations (draws, dispatches, ExecuteIndirect, clears, copies, resolves, occlusion
//! queries, aliasing) with random splits into command lists and ExecuteCommandLists calls. `lower` turns it into
//! M4DX's command records and puts in the barriers D3D12 requires, at random legal places (a whole transition or a
//! split one, early or late, sometimes through another state, sometimes left out where COMMON promotes). So
//! every program is valid and its contents are defined. Two checks:
//!
//! - `sync_fuzz_order`: no GPU work. The Metal calls M4DX makes are recorded (the encoder classes' methods are wrapped,
//!   `trace`), and from the barriers among them the test computes which command waits for which (`check`). Two commands
//!   that touch the same memory, one of them writing, must be ordered. This finds a missing wait whether or not the
//!   GPU happens to run into it.
//! - `sync_fuzz_gpu` (`--ignored`): the program runs through `Queue::submit_lists` and its contents are compared
//!   with those of a fully serialised run (one command per call, the queue idle in between, M4DX_BARRIERS=always).
//!
//!   cargo test --release --lib sync_fuzz_order -- --nocapture           FUZZ_SEED=<first> FUZZ_RUNS=<n> FUZZ_OPS=<n>
//!   cargo test --release --lib sync_fuzz_gpu -- --ignored --nocapture   the same, FUZZ_REPEAT=<runs per program>
//!   The two GPU tests use the shipped defaults; M4DX_COPY_TAIL=1 M4DX_SYNC_CHAIN=1 M4DX_PASS_WAR=1 M4DX_INPASS_SPLIT=1 set
//!   the switches. `sync_fuzz_order` turns all four on (FUZZ_ENV=1: takes them from the environment too);
//!   `sync_fuzz_order_default` holds the known failures of the defaults. FUZZ_DOC=1: Metal as documented, not as measured.
//!   `sync_fuzz_order_joined`: with M4DX_TS_MERGE=pass and M4DX_EI_CARRY=1 (sets the switches the guard asks for itself); FUZZ_TS=1: timestamps in the other tests.
//!   FUZZ_MISSING=1: only programs with a missing order, to see which of them go wrong on this GPU
//!   cargo test --release --lib sync_fuzz_in_pass -- --ignored --nocapture
//!   cargo test --release --lib sync_fuzz_power -- --nocapture           the check's own test
//! A failing program is reduced (operations taken out while it still fails) and printed.
use super::*;
use crate::device::{Heap, TexShape, Texture};
use crate::handles::{Object, into_handle};
use std::collections::{BTreeMap, HashMap};
use wire::*;

#[path = "sync_fuzz_trace.rs"]
pub(super) mod trace;
use trace::{Access, Who};

/// The tests share M4DX_BARRIERS' override and the wrapped Metal methods.
static ONE: Mutex<()> = Mutex::new(());

pub(super) fn at(pos: u32) {
    trace::at(pos);
}

const SIZE: u32 = 64;
/// Words of a buffer, texels of a texture.
const N: u32 = SIZE * SIZE;
const BYTES: u64 = N as u64 * 4;

const SHADERS: &str = "
#include <metal_stdlib>
using namespace metal;
struct P {
    device uint *ib[2]; device uint *ob[2];
    texture2d<float> it[2]; texture2d<float, access::write> ot; depth2d<float> dt;
    uint ibn, itn, obn, otn, seed, spin, dn, rmw;
    device uint *vb; texture2d<float> vt; device uint *vo;
    uint vbn, vtn, von, vspin; float z; uint pad;
};
static uint mix(uint a, uint b) { a ^= b + 0x9e3779b9u + (a << 6) + (a >> 2); a *= 0x85ebca6bu; return a ^ (a >> 13); }
static uint pack(float4 c) { uint4 v = uint4(round(saturate(c) * 255)); return v.x | v.y << 8 | v.z << 16 | v.w << 24; }
static float4 unpack(uint v) { return float4(v & 255, v >> 8 & 255, v >> 16 & 255, v >> 24) / 255.0; }
static uint spin(uint v, uint n) { for (uint i = 0; i < n; i++) v = v * 1664525u + 1013904223u; return v; }
static uint inputs(constant P &p, uint v, uint i) {
    uint2 xy = 63 - uint2(i % 64, i / 64); // another pixel's
    for (uint k = 0; k < p.ibn; k++) v = mix(v, p.ib[k][4095 - i]);
    for (uint k = 0; k < p.itn; k++) v = mix(v, pack(p.it[k].read(xy)));
    if (p.dn) v = mix(v, as_type<uint>(p.dt.read(xy)));
    return spin(v, p.spin);
}
static void outputs(constant P &p, uint v, uint i) {
    for (uint k = 0; k < p.obn; k++) p.ob[k][i] = p.rmw ? mix(p.ob[k][i], v + k) : v + k;
    if (p.otn) p.ot.write(unpack(v), uint2(i % 64, i / 64));
}
kernel void cs(constant P &p [[buffer(0)]], uint i [[thread_position_in_grid]]) {
    if (i >= 4096) return;
    outputs(p, inputs(p, mix(p.seed, i), i), i);
}
// Indirect arguments: eight records of up to five words, and a count at word 60.
kernel void args(constant P &p [[buffer(0)]], uint i [[thread_position_in_grid]]) {
    if (i >= 64) return;
    uint v = spin(p.seed, p.spin);
    uint n = 16 + (p.seed % 4) * 16;
    uint r[5] = { n, 1, 1, 1, 1 };
    if (p.rmw) { r[0] = 3; r[1] = p.seed % 3 ? 1 : 0; r[2] = 0; r[3] = 0; r[4] = 0; }
    p.ob[0][i] = i == 60 ? 1 + (p.seed / 7) % 2 : i < 40 ? r[i % 5] + (v == 7) : 0;
}
struct V { float4 pos [[position]]; uint h [[flat]]; };
vertex V vs(constant P &p [[buffer(0)]], uint i [[vertex_id]]) {
    uint h = p.seed;
    if (p.vbn) for (uint k = 0; k < 64; k++) h = mix(h, p.vb[(k * 1021 + 4095) % 4096]);
    if (p.vtn) for (uint k = 0; k < 64; k++) h = mix(h, pack(p.vt.read(uint2(63 - k, k))));
    h = spin(h, p.vspin);
    if (p.von) for (uint k = i % 3; k < 4096; k += 3) p.vo[k] = h ^ k;
    return { float4(i % 3 == 1 ? 3 : -1, i % 3 == 2 ? 3 : -1, p.z, 1), h };
}
struct O1 { float4 a [[color(0)]]; };
struct O2 { float4 a [[color(0)]]; float4 b [[color(1)]]; };
static uint shade(V in, constant P &p) { uint i = uint(in.pos.y) * 64 + uint(in.pos.x); return inputs(p, mix(in.h, i), i); }
fragment O1 ps1(V in [[stage_in]], constant P &p [[buffer(0)]]) { return { unpack(shade(in, p)) }; }
fragment O2 ps2(V in [[stage_in]], constant P &p [[buffer(0)]]) { uint v = shade(in, p); return { unpack(v), unpack(~v) }; }
fragment O1 pw1(V in [[stage_in]], constant P &p [[buffer(0)]]) { uint v = shade(in, p); outputs(p, v, uint(in.pos.y) * 64 + uint(in.pos.x)); return { unpack(v) }; }
fragment O2 pw2(V in [[stage_in]], constant P &p [[buffer(0)]]) { uint v = shade(in, p); outputs(p, v, uint(in.pos.y) * 64 + uint(in.pos.x)); return { unpack(v), unpack(~v) }; }
fragment void pw0(V in [[stage_in]], constant P &p [[buffer(0)]]) { outputs(p, shade(in, p), uint(in.pos.y) * 64 + uint(in.pos.x)); }
";

/// `struct P` of the shaders.
#[repr(C)]
#[derive(Clone, Copy)]
struct Params {
    ib: [u64; 2],
    ob: [u64; 2],
    it: [u64; 2],
    ot: u64,
    dt: u64,
    ibn: u32,
    itn: u32,
    obn: u32,
    otn: u32,
    seed: u32,
    spin: u32,
    dn: u32,
    rmw: u32,
    vb: u64,
    vt: u64,
    vo: u64,
    vbn: u32,
    vtn: u32,
    von: u32,
    vspin: u32,
    z: f32,
    pad: u32,
}
const SLOT: u64 = 256;

fn zero<T>() -> T {
    // SAFETY: only used for plain-data records.
    unsafe { std::mem::zeroed() }
}

fn cmd<T>(op: u32, flags: u32, mut v: T) -> Vec<u8> {
    let h = m4dx_cmd_header { op: op as _, flags: flags as _, size: size_of::<T>() as _ };
    unsafe {
        std::ptr::write_unaligned(&mut v as *mut T as *mut m4dx_cmd_header, h);
        std::slice::from_raw_parts(&v as *const T as *const u8, size_of::<T>()).to_vec()
    }
}

#[derive(Clone)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        Rng((z ^ (z >> 31)) | 1)
    }
    fn raw(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn next(&mut self, n: u32) -> u32 {
        ((self.raw() >> 32) % n as u64) as u32
    }
    fn one_in(&mut self, n: u32) -> bool {
        self.next(n) == 0
    }
    fn pick<T: Copy>(&mut self, v: &[T]) -> T {
        v[self.next(v.len() as u32) as usize]
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Buffer,
    /// RGBA8, a render target and UAV.
    Colour,
    Depth,
    /// Four samples a pixel.
    Msaa,
    /// Indirect arguments.
    Args,
}

struct Res {
    name: &'static str,
    kind: Kind,
    handle: u64,
    va: u64,
    id: u64,
    mtl: usize,
    /// The memory it lives in: two placed resources share one.
    mem: u8,
    twin: Option<usize>,
}

const DEPTH: usize = 11;
const MSAA: usize = 12;
const ARGS: usize = 13;
/// Memory keys that aren't a resource's: the query heap, visibility counters.
const QUERIES: u32 = 100;
const COUNTERS: u32 = 101;
/// `+ item`: M4DX's rewritten indirect arguments.
const REWRITTEN: u32 = 1000;

const MAX_OPS: usize = 256;

struct World {
    q: Arc<Queue>,
    side: Arc<Queue>,
    fence: crate::device::Fence,
    fence_at: std::cell::Cell<u64>,
    device: Arc<Device>,
    res: Vec<Res>,
    query: (u64, Arc<Buffer>),
    params: Arc<Buffer>,
    params_h: u64,
    readback: (u64, Arc<Buffer>),
    cs: u64,
    cs_args: u64,
    /// By (colour targets, depth, samples, writes UAVs in the pixel shader).
    states: HashMap<(u32, bool, u32, bool), Retained<ProtocolObject<dyn MTLRenderPipelineState>>>,
    depth_state: Retained<ProtocolObject<dyn MTLDepthStencilState>>,
    pipelines: std::cell::RefCell<HashMap<(u32, bool, u32, Flags), u64>>,
}

/// How a draw's shaders use resources, as M4DX learns it from the shaders.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default, Debug)]
struct Flags {
    geo_srv: Option<u64>,
    geo_uav: Option<u64>,
    ps_uav: bool,
    /// UAVs only read.
    geo_uav_read: Option<u64>,
    ps_uav_read: bool,
    /// The vertex shader's resources are known (M4DX_RR_NARROW), not "any".
    known: bool,
}

impl World {
    fn new() -> Option<World> {
        // Which render targets are compressed depends on the profile earlier runs of a program of this name left behind;
        // the copies that go with it aren't modelled (and Metal's whole-texture copy is recorded twice).
        // SAFETY: tests; M4DX reads its settings when the device is made.
        unsafe { std::env::set_var("M4DX_RT_COMPRESS", "0") };
        let device = Arc::new(Device::create()?);
        let q = Arc::new(Queue::create(&device)?);
        let side = Arc::new(Queue::create(&device)?);
        let src = objc2_foundation::NSString::from_str(SHADERS);
        let lib = device.mtl.newLibraryWithSource_options_error(&src, None).map_err(|e| eprintln!("{e}")).expect("shaders");
        let f = |n: &str| lib.newFunctionWithName(&objc2_foundation::NSString::from_str(n)).expect("function");
        let mut states = HashMap::new();
        for (colours, depth, samples) in [(1u32, false, 1u32), (2, false, 1), (1, true, 1), (2, true, 1), (0, true, 1), (1, false, 4)] {
            for uav in [false, true] {
                let d = MTLRenderPipelineDescriptor::new();
                d.setVertexFunction(Some(&f("vs")));
                let ps = match (colours, uav) {
                    (0, false) => None,
                    (0, true) => Some("pw0"),
                    (1, false) => Some("ps1"),
                    (1, true) => Some("pw1"),
                    (_, false) => Some("ps2"),
                    (_, true) => Some("pw2"),
                };
                if let Some(ps) = ps {
                    d.setFragmentFunction(Some(&f(ps)));
                }
                for i in 0..colours as usize {
                    unsafe { d.colorAttachments().objectAtIndexedSubscript(i) }.setPixelFormat(MTLPixelFormat::RGBA8Unorm);
                }
                if depth {
                    d.setDepthAttachmentPixelFormat(MTLPixelFormat::Depth32Float);
                }
                d.setRasterSampleCount(samples as _);
                states.insert((colours, depth, samples, uav), device.mtl.newRenderPipelineStateWithDescriptor_error(&d).expect("pipeline"));
            }
        }
        let e = MTLDepthStencilDescriptor::new();
        e.setDepthCompareFunction(MTLCompareFunction::LessEqual);
        e.setDepthWriteEnabled(true);
        let depth_state = device.mtl.newDepthStencilStateWithDescriptor(&e)?;
        let kernel = |n: &str| {
            let any = || crate::uavres::UavUse { access: true, writes: true, any: true, ..Default::default() };
            into_handle(Object::ComputePipeline(Arc::new(crate::pipeline::ComputePipeline {
                device: device.clone(),
                state: crate::pso_defer::Lazy::ready(device.mtl.newComputePipelineStateWithFunction_error(&f(n)).expect("kernel")),
                tg_size: MTLSize { width: 64, height: 1, depth: 1 },
                rootsig: None,
                hash: 1,
                skip: false,
                uav: any(),
                srv: any(),
            })))
        };
        let mut res = Vec::new();
        let buffer = |res: &mut Vec<Res>, name, kind, b: Buffer, mem, twin| {
            let (va, mtl) = (b.gpu_va, &*b.mtl.0 as *const _ as *const u8 as usize);
            let len = b.mtl.length() as u64;
            let handle = into_handle(Object::Buffer(Arc::new(b)));
            crate::uavres::add_buffer(handle, va, len, 0);
            res.push(Res { name, kind, handle, va, id: 0, mtl, mem, twin });
        };
        for (i, name) in ["B0", "B1", "B2", "B3"].into_iter().enumerate() {
            buffer(&mut res, name, Kind::Buffer, Buffer::create(&device, BYTES, M4DX_HEAP_DEFAULT)?, i as u8, None);
        }
        let heap = Arc::new(Heap::create(&device, 1 << 20, M4DX_HEAP_DEFAULT)?);
        for (i, name) in ["PB0", "PB1"].into_iter().enumerate() {
            buffer(&mut res, name, Kind::Buffer, Buffer::create_placed(&heap, BYTES, 0)?, 4, Some(5 - i));
        }
        let texture = |res: &mut Vec<Res>, name, kind, t: Texture, mem, twin| {
            let (id, mtl) = (t.mtl.gpuResourceID().to_raw(), &*t.mtl.0 as *const _ as *const u8 as usize);
            let handle = into_handle(Object::Texture(Arc::new(t)));
            crate::uavres::add_id(id, handle);
            res.push(Res { name, kind, handle, va: 0, id, mtl, mem, twin });
        };
        let colour = M4DX_TEXTURE_RENDER_TARGET | M4DX_TEXTURE_UNORDERED;
        for (i, name) in ["T0", "T1", "T2"].into_iter().enumerate() {
            texture(&mut res, name, Kind::Colour, Texture::create(&device, SIZE, SIZE, 28, colour, 1, 1)?, 5 + i as u8, None);
        }
        let shape = TexShape::simple_2d(SIZE, SIZE, 28, colour);
        for (i, name) in ["PT0", "PT1"].into_iter().enumerate() {
            texture(&mut res, name, Kind::Colour, Texture::create_shaped(&device, &shape, Some((&heap, 512 << 10)))?, 8, Some(10 - i));
        }
        texture(&mut res, "D", Kind::Depth, Texture::create(&device, SIZE, SIZE, 40, M4DX_TEXTURE_DEPTH_STENCIL, 1, 1)?, 9, None);
        let ms = TexShape { samples: 4, ..TexShape::simple_2d(SIZE, SIZE, 28, M4DX_TEXTURE_RENDER_TARGET) };
        texture(&mut res, "M", Kind::Msaa, Texture::create_shaped(&device, &ms, None)?, 10, None);
        buffer(&mut res, "ARGS", Kind::Args, Buffer::create(&device, 256, M4DX_HEAP_DEFAULT)?, 11, None);
        assert!(res[DEPTH].kind == Kind::Depth && res[MSAA].kind == Kind::Msaa && res[ARGS].kind == Kind::Args);
        let buf = |kind, size| Buffer::create(&device, size, kind).map(Arc::new);
        let (query, params, readback) = (buf(M4DX_HEAP_DEFAULT, 256)?, buf(M4DX_HEAP_UPLOAD, SLOT * MAX_OPS as u64)?, buf(M4DX_HEAP_READBACK, BYTES * 16)?);
        let h = |b: &Arc<Buffer>| into_handle(Object::Buffer(b.clone()));
        let (cs, cs_args) = (kernel("cs"), kernel("args"));
        device.commit_residency();
        let w = World {
            fence: crate::device::Fence::create(&device, 0)?,
            fence_at: Default::default(),
            q,
            side,
            query: (h(&query), query),
            params_h: h(&params),
            params,
            readback: (h(&readback), readback),
            cs,
            cs_args,
            states,
            depth_state,
            pipelines: Default::default(),
            res,
            device,
        };
        Some(w)
    }

    fn pipeline(&self, colours: u32, depth: bool, samples: u32, f: Flags) -> u64 {
        *self.pipelines.borrow_mut().entry((colours, depth, samples, f)).or_insert_with(|| {
            let mut rt_formats = [0; 8];
            rt_formats[..colours as usize].fill(28);
            let ds = || depth.then(|| Mtl(self.depth_state.clone()));
            let keys: Vec<u64> = f.geo_srv.iter().chain(&f.geo_uav).chain(&f.geo_uav_read).copied().collect();
            into_handle(Object::Pipeline(Arc::new(crate::pipeline::Pipeline {
                device: self.device.clone(),
                state: crate::pso_defer::Lazy::ready(self.states[&(colours, depth, samples, f.ps_uav)].clone()),
                depth_stencil: [ds(), None, None, None],
                cull: MTLCullMode::None,
                front_ccw: false,
                fill: MTLTriangleFillMode::Fill,
                depth_bias: (0.0, 0.0, 0.0),
                depth_clip: true,
                rootsig: None,
                needs_draw_params: false,
                skip: false,
                rt_formats,
                sample_count: samples,
                emu: None,
                so: None,
                depth_variants: None,
                strip_cut: 0,
                geo_reads: !keys.is_empty(),
                writes_uavs: f.ps_uav || f.geo_uav.is_some(),
                geo_writes_uavs: f.geo_uav.is_some(),
                geo_uav_access: f.geo_uav.is_some() || f.geo_uav_read.is_some(),
                uav_access: f.ps_uav || f.ps_uav_read || f.geo_uav.is_some() || f.geo_uav_read.is_some(),
                vb_slots: 0,
                shader_hashes: [2, 2],
                rr_geo: crate::uavres::UavUse { access: !keys.is_empty(), any: !f.known, test_keys: f.known.then_some(keys), ..Default::default() },
                rtc_ps: Default::default(),
            })))
        })
    }
}

// ---- programs ----

#[derive(Clone, Copy, PartialEq, Debug)]
enum K {
    Dispatch,
    Draw,
    /// A draw between BeginQuery and EndQuery.
    QueryDraw,
    ClearTarget,
    ClearDepth,
    ClearUav,
    CopyBuffer,
    CopyTexture,
    TextureToBuffer,
    BufferToTexture,
    Resolve,
    ResolveQuery,
    WriteImmediate,
    WriteArgs,
    IndirectDispatch,
    IndirectDraw,
    /// A placed resource takes its twin's memory over: aliasing barrier, then a full clear.
    Alias,
    /// Barriers D3D12 doesn't require here.
    Noise,
    /// List boundary, ExecuteCommandLists boundary.
    List,
    Call,
}

#[derive(Clone, Copy, Debug)]
struct Op {
    k: K,
    /// Everything random about it, so an operation stays the same when others are taken out.
    seed: u64,
}

/// What a program draws from: few resources, so operations meet.
#[derive(Clone, Debug)]
struct Pool {
    buffers: Vec<usize>,
    textures: Vec<usize>,
    /// (first target, second or MAX, depth).
    targets: Vec<(usize, usize, bool)>,
    /// One in `via` transitions goes through another state.
    via: u32,
    /// Shader loop lengths are up to this.
    spin: u32,
    /// Most draws use UAVs, mainly in the vertex shader, reading or writing them (Program::vertex).
    vertex: bool,
    /// What vertex shaders write is read as a constant buffer, after UAV barriers and passes in between that don't
    /// touch it (Program::constant).
    constant: bool,
}

#[derive(Clone, Debug)]
struct Program {
    pool: Pool,
    ops: Vec<Op>,
}

impl Program {
    fn random(seed: u64, ops: u32, spin: u32) -> Program {
        let mut r = Rng::new(seed);
        let take = |r: &mut Rng, all: &[usize], n: u32| {
            let mut v = all.to_vec();
            while v.len() > n as usize {
                v.remove(r.next(v.len() as u32) as usize);
            }
            v
        };
        let n = 1 + r.next(4);
        let buffers = take(&mut r, &[0, 1, 2, 3, 4, 5], n);
        let n = 1 + r.next(4);
        let textures = take(&mut r, &[6, 7, 8, 9, 10], n);
        let targets = (0..1 + r.next(3))
            .map(|_| {
                let a = r.pick(&textures);
                let b = r.pick(&textures);
                (a, if a == b || r.one_in(2) { usize::MAX } else { b }, r.one_in(3))
            })
            .collect();
        let pool = Pool { buffers, textures, targets, via: r.pick(&[2, 4, 1000]), spin, vertex: false, constant: false };
        use K::*;
        let all = [
            Dispatch, Dispatch, Dispatch, Draw, Draw, Draw, Draw, Draw, Draw, QueryDraw, ClearTarget, ClearTarget, ClearDepth, ClearUav, ClearUav, CopyBuffer, CopyBuffer, CopyTexture,
            TextureToBuffer, BufferToTexture, Resolve, ResolveQuery, WriteImmediate, WriteArgs, WriteArgs, IndirectDispatch, IndirectDraw, IndirectDraw, Alias, Noise,
        ];
        // Some programs use few kinds of operations.
        let kinds: Vec<K> = if r.one_in(3) { (0..3 + r.next(4)).map(|_| r.pick(&all)).collect() } else { all.to_vec() };
        let (list, call) = (r.pick(&[2, 3, 6]), r.pick(&[8, 20, 1000]));
        let mut v = Vec::new();
        for _ in 0..ops {
            if r.one_in(call) {
                v.push(Op { k: Call, seed: r.raw() });
            } else if r.one_in(list) {
                v.push(Op { k: List, seed: r.raw() });
            }
            v.push(Op { k: r.pick(&kinds), seed: r.raw() });
        }
        Program { pool, ops: v }
    }

    /// The same program, mostly draws, dispatches and UAV barriers: vertex shaders write UAVs and read constant buffers,
    /// or use nothing.
    fn constant(mut self) -> Program {
        (self.pool.vertex, self.pool.constant) = (true, true);
        for o in &mut self.ops {
            if !matches!(o.k, K::List | K::Call | K::Dispatch | K::Draw) {
                o.k = if o.seed >> 40 & 1 == 0 { K::Draw } else { K::Noise };
            }
        }
        self
    }

    /// The same program with more draws, and UAVs in most vertex shaders (M4DX_UAV_STAGE).
    fn vertex(mut self) -> Program {
        self.pool.vertex = true;
        for o in &mut self.ops {
            if matches!(o.k, K::QueryDraw | K::ClearTarget | K::ClearDepth | K::Resolve | K::CopyTexture) && o.seed >> 40 & 1 == 0 {
                o.k = K::Draw;
            }
        }
        self
    }
}

/// A command (or a barrier) of a lowered program.
#[derive(Clone)]
struct Item {
    bytes: Vec<u8>,
    text: String,
    split: Option<K>,
    barrier: bool,
    accesses: Vec<Access>,
    /// Copies and resolves: (memory, written). The recording must show them (`unordered_digest`).
    copies: Vec<(u32, bool)>,
}

struct State {
    d3d: u32,
    /// Reached from COMMON without a barrier.
    promoted: bool,
    /// UAV accesses since the last UAV barrier: (read, written).
    uav: (bool, bool),
    /// Placed: its contents are its own (it was the last of the two to be activated).
    live: bool,
    /// Index after the last item that involves it.
    after: usize,
}

const READS: u32 = 0x1 | 0x2 | 0x20 | 0x40 | 0x80 | 0x200 | 0x800 | 0x2000;

struct Lower<'a> {
    w: &'a World,
    p: &'a Program,
    items: Vec<Item>,
    st: Vec<State>,
    queries: u32,
    /// What the argument buffer holds: 0 nothing, 1 dispatches, 2 draws.
    args: u32,
    params: Vec<(usize, Params)>,
    /// UAVs of the command being put together: (resource, read, written).
    uses: Vec<(usize, bool, bool)>,
}

fn transition(texture: u64, before: u32, after: u32, flags: u32) -> Vec<u8> {
    let mut c: m4dx_cmd_barrier_ext = zero();
    (c.b.texture, c.b.state_before, c.b.state_after) = (texture, before, after);
    (c.subresource, c.flags) = (u32::MAX, flags);
    cmd(M4DX_OP_BARRIER, 0, c)
}

impl<'a> Lower<'a> {
    fn new(w: &'a World, p: &'a Program) -> Lower<'a> {
        let st = w
            .res
            .iter()
            .map(|r| State {
                d3d: match r.kind {
                    Kind::Buffer | Kind::Args => 0,
                    Kind::Colour | Kind::Msaa => 4,
                    Kind::Depth => 0x10,
                },
                promoted: false,
                uav: (false, false),
                live: !r.name.ends_with('1') || r.twin.is_none(),
                after: 0,
            })
            .collect();
        Lower { w, p, items: Vec::new(), st, queries: 0, args: 0, params: Vec::new(), uses: Vec::new() }
    }

    fn insert(&mut self, at: usize, it: Item) {
        self.items.insert(at, it);
        for s in &mut self.st {
            if s.after > at {
                s.after += 1;
            }
        }
    }

    fn barrier(&mut self, at: usize, bytes: Vec<u8>, text: String) {
        self.insert(at, Item { bytes, text, split: None, barrier: true, accesses: Vec::new(), copies: Vec::new() });
    }

    /// Somewhere from `lo` to the end of the program so far, often the end.
    fn place(&self, r: &mut Rng, lo: usize) -> usize {
        let hi = self.items.len();
        if hi <= lo || r.one_in(2) { hi } else { lo + r.next((hi - lo) as u32 + 1) as usize }
    }

    fn change(&mut self, r: &mut Rng, i: usize, before: u32, after: u32) {
        let (h, name) = (self.w.res[i].handle, self.w.res[i].name);
        let at = self.place(r, self.st[i].after);
        if r.one_in(5) {
            // A split barrier.
            self.barrier(at, transition(h, before, after, 1), format!("  begin {name} {before:x} -> {after:x}"));
            self.st[i].after = at + 1;
            let end = self.place(r, at + 1);
            self.barrier(end, transition(h, before, after, 2), format!("  end {name} {before:x} -> {after:x}"));
            self.st[i].after = end + 1;
        } else {
            self.barrier(at, transition(h, before, after, 0), format!("  {name} {before:x} -> {after:x}"));
            self.st[i].after = at + 1;
        }
    }

    /// Every state `i` may be in.
    fn states(&self, i: usize) -> &'static [u32] {
        match self.w.res[i].kind {
            Kind::Buffer => &[0, 0x1, 0x8, 0x40, 0x80, 0xc0, 0x200, 0x400, 0x800, 0x41, 0xc1, 0x8c0],
            Kind::Args => &[0, 0x8, 0x200, 0x400, 0x800, 0x240],
            Kind::Colour => &[0, 0x4, 0x8, 0x40, 0x80, 0xc0, 0x400, 0x800, 0x8c0],
            Kind::Depth => &[0, 0x10, 0x20, 0x40, 0x80, 0xc0, 0xe0, 0x800],
            Kind::Msaa => &[0, 0x4, 0x2000],
        }
    }

    /// The barriers that bring resource `i` to `state` for the next command.
    fn need(&mut self, r: &mut Rng, i: usize, state: u32, reads: bool, writes: bool) {
        let cur = self.st[i].d3d;
        let read = |s: u32| s != 0 && s & !READS == 0;
        let buffer = matches!(self.w.res[i].kind, Kind::Buffer | Kind::Args);
        if state == 8 && cur == 8 {
            let (rd, wr) = self.st[i].uav;
            if wr || (rd && writes) {
                let lo = self.st.iter().filter(|s| s.uav.0 || s.uav.1).map(|s| s.after).max().unwrap_or(0);
                let at = self.place(r, lo);
                self.barrier(at, transition(0, 8, 8, 0), "  UAV barrier".into());
                self.st.iter_mut().for_each(|s| s.uav = (false, false));
            }
        } else if read(state) && read(cur) && cur & state == state {
        } else if cur == state && !read(state) {
            // The same write state: render target order, or a copy after a copy.
            if state == 0x400 {
                // D3D12 leaves copies into one resource unordered unless something is between them.
                self.change(r, i, 0x400, 0x800);
                self.change(r, i, 0x800, 0x400);
            }
        } else if read(state) && read(cur) && self.st[i].promoted && (buffer || (cur | state) & !0x8c0 == 0) {
            self.st[i].d3d |= state;
        } else if cur == 0 && !r.one_in(4) && (buffer || state & !0xcc0 == 0) {
            self.st[i].d3d = state;
            self.st[i].promoted = true;
        } else {
            let mut target = state;
            if read(state) && r.one_in(2) {
                let more: Vec<u32> = self.states(i).iter().copied().filter(|s| read(*s) && s & state == state).collect();
                target = r.pick(&more);
            }
            let mut cur = cur;
            while r.one_in(self.p.pool.via) {
                let via = r.pick(self.states(i));
                if via != cur && via != target {
                    self.change(r, i, cur, via);
                    cur = via;
                }
            }
            self.change(r, i, cur, target);
            self.st[i].d3d = target;
            self.st[i].promoted = false;
            self.st[i].uav = (false, false);
        }
        if state == 8 {
            // Noted when the command is there: a UAV barrier for its other resources comes before it.
            self.uses.push((i, reads, writes));
        }
    }

    fn push(&mut self, mut bytes: Vec<u8>, text: String, accesses: Vec<Access>) {
        // FUZZ_TS=1: a timestamp before and/or after about 3 of 4 commands (M4DX_TS_MERGE holds them over a pass).
        if env("FUZZ_TS", 0) != 0 || joined_test() {
            let n = self.items.len() as u64;
            let h = (n + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(bytes.len() as u64) >> 7;
            let mut t: m4dx_cmd_write_query = zero();
            (t.buffer, t.offset, t.size, t.kind) = (self.w.query.0, 64 + 8 * (n % 12), 8, M4DX_QUERY_TIMESTAMP);
            let stamp = cmd(M4DX_OP_WRITE_QUERY, 0, t);
            if h & 1 != 0 {
                bytes.splice(0..0, stamp.iter().copied());
            }
            if h & 2 != 0 {
                bytes.extend(stamp);
            }
        }
        let n = self.items.len() + 1;
        for (i, r) in self.w.res.iter().enumerate() {
            if accesses.iter().any(|a| a.mem == r.mem as u32) && self.st[i].live {
                self.st[i].after = n;
            }
        }
        for (i, reads, writes) in std::mem::take(&mut self.uses) {
            self.st[i].uav.0 |= reads;
            self.st[i].uav.1 |= writes;
        }
        self.items.push(Item { bytes, text, split: None, barrier: false, accesses, copies: Vec::new() });
    }

    /// The last command copied or resolved `s` to `d`.
    fn copied(&mut self, s: usize, d: usize) {
        let n = self.items.len();
        (self.st[d].after, self.st[s].after) = (n, n);
        self.items[n - 1].copies = vec![(self.w.res[s].mem as u32, false), (self.w.res[d].mem as u32, true)];
    }

    fn acc(&self, i: usize, who: Who, write: bool) -> Access {
        Access { mem: self.w.res[i].mem as u32, lo: 0, hi: u64::MAX, who, write }
    }

    fn live(&self, v: &[usize]) -> Vec<usize> {
        v.iter().copied().filter(|&i| self.st[i].live).collect()
    }

    fn op(&mut self, n: usize, op: Op) {
        let r = &mut Rng::new(op.seed);
        let (buffers, textures) = (self.live(&self.p.pool.buffers), self.live(&self.p.pool.textures));
        let w = self.w;
        let handle = |i: usize| w.res[i].handle;
        let name = |i: usize| w.res[i].name;
        match op.k {
            K::List | K::Call => {
                self.items.push(Item { bytes: Vec::new(), text: format!("---- {:?}", op.k), split: Some(op.k), barrier: false, accesses: Vec::new(), copies: Vec::new() });
                if op.k == K::Call {
                    let n = self.items.len();
                    for (s, r) in self.st.iter_mut().zip(&w.res) {
                        s.after = n;
                        s.uav = (false, false);
                        // Decay at the end of ExecuteCommandLists.
                        if matches!(r.kind, Kind::Buffer | Kind::Args) || s.promoted && s.d3d & !READS == 0 {
                            (s.d3d, s.promoted) = (0, false);
                        }
                    }
                }
            }
            K::Dispatch | K::IndirectDispatch | K::WriteArgs => {
                let mut p: Params = zero();
                (p.seed, p.spin) = (op.seed as u32, if r.one_in(3) { r.next(self.p.pool.spin + 1) } else { 0 });
                let mut acc = Vec::new();
                let mut text = format!("{n}: {:?}", op.k);
                let mut bytes = Vec::new();
                let mut groups = r.pick(&[64, 64, 64, 32]);
                let mut indirect = None;
                if op.k == K::WriteArgs {
                    self.need(r, ARGS, 8, false, true);
                    p.obn = 1;
                    p.ob[0] = w.res[ARGS].va;
                    p.rmw = r.next(2);
                    self.args = 1 + p.rmw;
                    text += &format!(" ({})", if p.rmw == 1 { "draws" } else { "dispatches" });
                    acc.push(self.acc(ARGS, Who::Dispatch, true));
                    groups = 1;
                } else {
                    if op.k == K::IndirectDispatch {
                        if self.args != 1 {
                            return;
                        }
                        self.need(r, ARGS, 0x200, true, false);
                        indirect = Some(r.one_in(2));
                    }
                    let mut used = Vec::new();
                    self.outputs(r, &mut p, &mut used, Who::Dispatch, &mut acc, &mut text, &buffers, &textures, true);
                    self.inputs(r, &mut p, &mut used, Who::Dispatch, 0x40, &mut acc, &mut text, &buffers, &textures);
                }
                self.params.push((n, p));
                let mut c: m4dx_cmd_set_handle = zero();
                c.handle = if op.k == K::WriteArgs { w.cs_args } else { w.cs };
                bytes.extend(self.heap(n));
                bytes.extend(cmd(M4DX_OP_SET_PIPELINE, 0, c));
                match indirect {
                    Some(counted) => bytes.extend(self.indirect(M4DX_INDIRECT_DISPATCH, 1, counted, &mut acc, &mut text, Who::Dispatch)),
                    None => {
                        let mut c: m4dx_cmd_dispatch = zero();
                        (c.x, c.y, c.z) = (groups, 1, 1);
                        bytes.extend(cmd(M4DX_OP_DISPATCH, 0, c));
                    }
                }
                self.push(bytes, text, acc);
            }
            K::Draw | K::QueryDraw | K::IndirectDraw => {
                let indirect = op.k == K::IndirectDraw;
                if indirect && self.args != 2 {
                    return;
                }
                let msaa = r.one_in(8);
                let (a, b, mut depth) = if msaa { (MSAA, usize::MAX, false) } else { r.pick(&self.p.pool.targets) };
                let mut colours: Vec<usize> = [a, b].into_iter().filter(|&i| i != usize::MAX && self.st[i].live).collect();
                if depth && r.one_in(4) {
                    colours.clear();
                }
                if colours.is_empty() {
                    depth = true;
                }
                let mut acc = Vec::new();
                let mut text = format!("{n}: {:?} to {}{}", op.k, colours.iter().map(|&i| name(i)).collect::<Vec<_>>().join(","), if depth { " D" } else { "" });
                let mut used = colours.clone();
                for &i in &colours {
                    self.need(r, i, 4, true, true);
                }
                if depth {
                    used.push(DEPTH);
                    self.need(r, DEPTH, 0x10, true, true);
                }
                let mut p: Params = zero();
                (p.seed, p.z) = (op.seed as u32, r.next(16) as f32 / 16.0);
                p.spin = if r.one_in(3) { r.next(self.p.pool.spin + 1) } else { 0 };
                p.vspin = if r.one_in(4) { r.next(self.p.pool.spin * 8 + 1) } else { 0 };
                let mut f = Flags { known: r.one_in(2), ..Default::default() };
                if indirect {
                    self.need(r, ARGS, 0x200, true, false);
                }
                let geo = self.p.pool.vertex;
                let constant = self.p.pool.constant;
                if geo && r.next(4) >= if constant { 3 } else { 1 } && !buffers.is_empty() {
                    let i = r.pick(&buffers);
                    // The indirect arguments too, but only where the program doesn't run: the shader writes 16 KB.
                    if !constant && !indirect && self.p.pool.spin == 0 && r.one_in(6) {
                        self.need(r, ARGS, 8, false, true);
                        f.geo_uav = Some(handle(ARGS));
                        self.args = 1 + r.next(2);
                        text += " VS writes ARGS";
                        acc.push(self.acc(ARGS, Who::Vertex, true));
                    } else if !constant && r.one_in(3) {
                        self.need(r, i, 8, true, false);
                        used.push(i);
                        (p.vbn, p.vb, f.geo_uav_read) = (1, w.res[i].va, Some(handle(i)));
                        text += &format!(" VS reads UAV {}", name(i));
                        acc.push(self.acc(i, Who::Vertex, false));
                    } else {
                        self.need(r, i, 8, false, true);
                        used.push(i);
                        (p.von, p.vo, f.geo_uav) = (1, w.res[i].va, Some(handle(i)));
                        text += &format!(" VS writes {}", name(i));
                        acc.push(self.acc(i, Who::Vertex, true));
                    }
                }
                if geo && r.one_in(5) && !colours.is_empty() {
                    // The pixel shader only reads a UAV.
                    let all: Vec<usize> = buffers.iter().copied().filter(|i| !used.contains(i)).collect();
                    if !all.is_empty() {
                        let i = r.pick(&all);
                        self.need(r, i, 8, true, false);
                        used.push(i);
                        p.ib[0] = w.res[i].va;
                        p.ibn = 1;
                        f.ps_uav_read = true;
                        text += &format!(" PS reads UAV {}", name(i));
                        acc.push(self.acc(i, Who::Fragment, false));
                    }
                }
                let uses_uavs = r.one_in(if geo { 6 } else { 4 });
                if uses_uavs {
                    if !geo && r.one_in(3) && !buffers.is_empty() {
                        let i = r.pick(&buffers);
                        self.need(r, i, 8, false, true);
                        used.push(i);
                        (p.von, p.vo, f.geo_uav) = (1, w.res[i].va, Some(handle(i)));
                        text += &format!(" VS writes {}", name(i));
                        acc.push(self.acc(i, Who::Vertex, true));
                    } else {
                        let before = acc.len();
                        self.outputs(r, &mut p, &mut used, Who::Fragment, &mut acc, &mut text, &buffers, &textures, false);
                        f.ps_uav = acc.len() > before;
                    }
                }
                // What the vertex and the pixel shader read: maybe the same resource, then in one state.
                let vertex = if p.vbn == 0 && r.one_in(if geo { 2 } else { 3 }) {
                    let all: Vec<usize> = buffers.iter().chain(&textures).copied().filter(|i| !used.contains(i)).collect();
                    (!all.is_empty()).then(|| r.pick(&all))
                } else {
                    None
                };
                if let Some(i) = vertex {
                    let cb = w.res[i].kind == Kind::Buffer && (r.one_in(3) || constant);
                    self.need(r, i, if cb { 0x1 } else { 0x40 }, true, false);
                    used.push(i);
                    if w.res[i].kind == Kind::Buffer {
                        (p.vbn, p.vb) = (1, w.res[i].va);
                    } else {
                        (p.vtn, p.vt) = (1, w.res[i].id);
                    }
                    if !cb {
                        f.geo_srv = Some(handle(i));
                    }
                    text += &format!(" VS reads {}{}", name(i), if cb { " (CBV)" } else { "" });
                    acc.push(self.acc(i, Who::Vertex, false));
                }
                if !colours.is_empty() || f.ps_uav {
                    self.inputs(r, &mut p, &mut used, Who::Fragment, 0x80, &mut acc, &mut text, &buffers, &textures);
                }
                self.params.push((n, p));
                let mut t: m4dx_cmd_set_render_targets = zero();
                t.count = colours.len() as _;
                for (k, &i) in colours.iter().enumerate() {
                    t.rt[k] = m4dx_rt_view { texture: handle(i), format: 28, mip: 0, slice: 0, slices: 1 };
                }
                if depth {
                    t.has_depth = 1;
                    t.depth = m4dx_rt_view { texture: handle(DEPTH), format: 40, mip: 0, slice: 0, slices: 1 };
                }
                let mut s: m4dx_cmd_set_scissors = zero();
                s.count = 1;
                let full = r.one_in(3);
                let (x, y) = (r.next(SIZE / 2) as i32, r.next(SIZE / 2) as i32);
                s.rect[0] = if full { m4dx_rect { left: 0, top: 0, right: SIZE as _, bottom: SIZE as _ } } else { m4dx_rect { left: x, top: y, right: x + 32, bottom: y + 32 } };
                let mut h: m4dx_cmd_set_handle = zero();
                h.handle = w.pipeline(colours.len() as _, depth, if msaa { 4 } else { 1 }, f);
                let mut bytes = [self.heap(n), cmd(M4DX_OP_SET_RENDER_TARGETS, 0, t), cmd(M4DX_OP_SET_SCISSORS, 0, s), cmd(M4DX_OP_SET_PIPELINE, 0, h)].concat();
                let mut q: m4dx_cmd_write_query = zero();
                let slot = r.next(8);
                (q.buffer, q.offset, q.size, q.kind) = (w.query.0, 8 * slot as u64, 8, M4DX_QUERY_OCCLUSION_BEGIN);
                if op.k == K::QueryDraw {
                    bytes.extend(cmd(M4DX_OP_WRITE_QUERY, 0, q));
                    acc.push(Access { mem: COUNTERS, lo: 0, hi: u64::MAX, who: Who::Fragment, write: false });
                }
                if indirect {
                    let counted = r.one_in(2);
                    bytes.extend(self.indirect(M4DX_INDIRECT_DRAW, if f.ps_uav || f.geo_uav.is_some() { 1 } else { 2 }, counted, &mut acc, &mut text, Who::Vertex));
                } else {
                    let mut c: m4dx_cmd_draw = zero();
                    (c.vertex_count, c.instance_count) = (3, 1);
                    bytes.extend(cmd(M4DX_OP_DRAW, 0, c));
                }
                if op.k == K::QueryDraw {
                    q.kind = r.pick(&[M4DX_QUERY_OCCLUSION_END, M4DX_QUERY_BINARY_END]);
                    bytes.extend(cmd(M4DX_OP_WRITE_QUERY, 0, q));
                    text += &format!(" query {slot}");
                    self.queries |= 1 << slot;
                }
                self.push(bytes, text, acc);
                for i in colours.into_iter().chain(depth.then_some(DEPTH)) {
                    self.st[i].after = self.items.len();
                }
            }
            K::ClearTarget => {
                let all: Vec<usize> = textures.iter().copied().chain([MSAA]).collect();
                let i = r.pick(&all);
                self.need(r, i, 4, false, true);
                let mut c: m4dx_cmd_clear_rtv = zero();
                (c.texture, c.dxgi_format, c.rgba) = (handle(i), 28, [r.next(5) as f32 / 4.0, r.next(2) as f32, 0.0, 1.0]);
                // No partial clears of the multisampled target: with full-pixel draws its samples stay equal either way.
                let rect = r.one_in(3);
                if rect {
                    let (x, y) = (r.next(SIZE / 2) as i32, r.next(SIZE / 2) as i32);
                    (c.has_rect, c.rect) = (1, m4dx_rect { left: x, top: y, right: x + 32, bottom: y + 32 });
                }
                self.push(cmd(M4DX_OP_CLEAR_RTV, 0, c), format!("{n}: ClearTarget {}{}", name(i), if rect { " rect" } else { "" }), vec![]);
                self.st[i].after = self.items.len();
            }
            K::ClearDepth => {
                self.need(r, DEPTH, 0x10, false, true);
                let mut c: m4dx_cmd_clear_dsv = zero();
                (c.texture, c.depth, c.flags) = (handle(DEPTH), r.pick(&[1.0, 0.5]), 1);
                if r.one_in(3) {
                    (c.has_rect, c.rect) = (1, m4dx_rect { left: 8, top: 8, right: 40, bottom: 40 });
                }
                self.push(cmd(M4DX_OP_CLEAR_DSV, 0, c), format!("{n}: ClearDepth{}", if c.has_rect != 0 { " rect" } else { "" }), vec![]);
                self.st[DEPTH].after = self.items.len();
            }
            K::ClearUav => {
                let all: Vec<usize> = buffers.iter().chain(&textures).copied().collect();
                if all.is_empty() {
                    return;
                }
                let i = r.pick(&all);
                self.need(r, i, 8, false, true);
                let (bytes, a) = self.clear_uav(r, i, false);
                self.push(bytes, format!("{n}: ClearUav {}", name(i)), vec![a]);
            }
            K::CopyBuffer => {
                if buffers.len() < 2 {
                    return;
                }
                let d = r.pick(&buffers);
                let rest: Vec<usize> = buffers.iter().copied().filter(|&i| i != d).collect();
                let s = r.pick(&rest);
                self.need(r, s, 0x800, true, false);
                self.need(r, d, 0x400, false, true);
                let mut c: m4dx_cmd_copy_buffer = zero();
                let part = r.one_in(2) as u64;
                (c.dst, c.src, c.size) = (handle(d), handle(s), BYTES >> part);
                (c.dst_offset, c.src_offset) = (part * r.next(2) as u64 * BYTES / 2, part * r.next(2) as u64 * BYTES / 2);
                self.push(cmd(M4DX_OP_COPY_BUFFER, 0, c), format!("{n}: Copy {} <- {}", name(d), name(s)), vec![]);
                self.copied(s, d);
            }
            K::CopyTexture | K::Resolve => {
                let resolve = op.k == K::Resolve;
                if textures.is_empty() || !resolve && textures.len() < 2 {
                    return;
                }
                let d = r.pick(&textures);
                let rest: Vec<usize> = textures.iter().copied().filter(|&i| i != d).collect();
                let s = if resolve { MSAA } else { r.pick(&rest) };
                self.need(r, s, if resolve { 0x2000 } else { 0x800 }, true, false);
                // RESOLVE_DEST isn't in the state lists above; there and back.
                self.need(r, d, 0x400, false, true);
                let bytes = if resolve {
                    let mut c: m4dx_cmd_resolve = zero();
                    (c.src, c.dst, c.format) = (handle(s), handle(d), 28);
                    if r.one_in(3) {
                        (c.has_region, c.rect, c.dst_x, c.dst_y) = (1, [0, 0, 32, 32], 16, 8);
                    }
                    [transition(handle(d), 0x400, 0x1000, 0), cmd(M4DX_OP_RESOLVE, 0, c), transition(handle(d), 0x1000, 0x400, 0)].concat()
                } else {
                    let mut c: m4dx_cmd_copy_texture = zero();
                    (c.src, c.dst) = (handle(s), handle(d));
                    cmd(M4DX_OP_COPY_TEXTURE, 0, c)
                };
                self.push(bytes, format!("{n}: {:?} {} <- {}", op.k, name(d), name(s)), vec![]);
                self.copied(s, d);
            }
            K::TextureToBuffer | K::BufferToTexture => {
                let all: Vec<usize> = if op.k == K::TextureToBuffer { textures.iter().copied().chain([DEPTH]).collect() } else { textures };
                if all.is_empty() || buffers.is_empty() {
                    return;
                }
                let (t, b) = (r.pick(&all), r.pick(&buffers));
                let to_buffer = op.k == K::TextureToBuffer;
                self.need(r, t, if to_buffer { 0x800 } else { 0x400 }, to_buffer, !to_buffer);
                self.need(r, b, if to_buffer { 0x400 } else { 0x800 }, !to_buffer, to_buffer);
                let mut c: m4dx_cmd_copy_buffer_to_texture = zero();
                (c.src, c.dst, c.row_pitch, c.rows_per_image, c.w, c.hgt, c.d) = (handle(b), handle(t), SIZE * 4, SIZE, SIZE, SIZE, 1);
                let (o, text) = if to_buffer { (M4DX_OP_COPY_TEXTURE_TO_BUFFER, format!("{n}: Copy {} <- {}", name(b), name(t))) } else { (M4DX_OP_COPY_BUFFER_TO_TEXTURE, format!("{n}: Copy {} <- {}", name(t), name(b))) };
                self.push(cmd(o, 0, c), text, vec![]);
                let (s, d) = if to_buffer { (t, b) } else { (b, t) };
                self.copied(s, d);
            }
            K::ResolveQuery => {
                if self.queries == 0 || buffers.is_empty() {
                    return;
                }
                let written: Vec<u32> = (0..8).filter(|i| self.queries >> i & 1 != 0).collect();
                let (slot, b) = (r.pick(&written), r.pick(&buffers));
                self.need(r, b, 0x400, false, true);
                let mut c: m4dx_cmd_copy_buffer = zero();
                (c.dst, c.src, c.src_offset, c.dst_offset, c.size) = (handle(b), w.query.0, 8 * slot as u64, 64, 8);
                self.push(cmd(M4DX_OP_COPY_BUFFER, M4DX_CMD_UNPREDICATED, c), format!("{n}: ResolveQuery {slot} to {}", name(b)), vec![]);
                self.st[b].after = self.items.len();
            }
            K::WriteImmediate => {
                if buffers.is_empty() {
                    return;
                }
                let b = r.pick(&buffers);
                self.need(r, b, 0x400, false, true);
                let mut c: m4dx_cmd_write_immediate = zero();
                (c.gpu_va, c.value) = (w.res[b].va + 4 * r.next(N) as u64, op.seed as u32);
                let a = Access { who: Who::Own, ..self.acc(b, Who::Own, true) };
                self.push(cmd(M4DX_OP_WRITE_IMMEDIATE, 0, c), format!("{n}: WriteImmediate {}", name(b)), vec![a]);
            }
            K::Alias => {
                let i = r.pick(&[4, 9]);
                let (old, new) = if self.st[i].live { (i, i + 1) } else { (i + 1, i) };
                // After everything that used the memory, and before the new resource's first use.
                let texture = w.res[new].kind == Kind::Colour;
                let mut bytes = transition(0, 0, 0, 0);
                if texture {
                    for (t, kind) in [(old, M4DX_DISCARD_ALIAS_BEFORE), (new, M4DX_DISCARD_ALIAS_AFTER)] {
                        let mut c: m4dx_cmd_discard = zero();
                        (c.texture, c.kind, c.mip, c.planes) = (handle(t), kind, M4DX_DISCARD_ALL, 3);
                        bytes.extend(cmd(M4DX_OP_DISCARD, 0, c));
                    }
                }
                self.st.iter_mut().for_each(|s| s.uav = (false, false));
                let k = self.items.len();
                self.barrier(k, bytes, format!("  aliasing {} -> {}", name(old), name(new)));
                (self.st[old].live, self.st[new].live, self.st[new].after) = (false, true, k + 1);
                if texture {
                    self.need(r, new, 4, false, true);
                    let mut c: m4dx_cmd_clear_rtv = zero();
                    (c.texture, c.dxgi_format, c.rgba) = (handle(new), 28, [0.25, 0.5, 1.0, 1.0]);
                    self.push(cmd(M4DX_OP_CLEAR_RTV, 0, c), format!("{n}: ClearTarget {}", name(new)), vec![]);
                    self.st[new].after = self.items.len();
                } else {
                    self.need(r, new, 8, false, true);
                    let (bytes, a) = self.clear_uav(r, new, true);
                    self.push(bytes, format!("{n}: ClearUav {}", name(new)), vec![a]);
                }
            }
            K::Noise => {
                let at = self.items.len();
                match if self.p.pool.constant { 0 } else { r.next(3) } {
                    0 => {
                        self.barrier(at, transition(0, 8, 8, 0), "  UAV barrier (extra)".into());
                        self.st.iter_mut().for_each(|s| s.uav = (false, false));
                    }
                    1 => {
                        self.barrier(at, transition(0, 0, 0, 0), "  aliasing barrier (extra)".into());
                        self.st.iter_mut().for_each(|s| s.uav = (false, false));
                    }
                    _ => {
                        let all: Vec<usize> = buffers.iter().chain(&textures).copied().collect();
                        if all.is_empty() {
                            return;
                        }
                        let i = r.pick(&all);
                        let to = r.pick(self.states(i));
                        if self.st[i].d3d != to {
                            self.change(r, i, self.st[i].d3d, to);
                            (self.st[i].d3d, self.st[i].promoted, self.st[i].uav) = (to, false, (false, false));
                        }
                    }
                }
            }
        }
    }

    fn heap(&self, n: usize) -> Vec<u8> {
        let mut c: m4dx_cmd_descriptor_heaps = zero();
        c.resource_heap_va = self.w.params.gpu_va + n as u64 * SLOT;
        cmd(M4DX_OP_SET_DESCRIPTOR_HEAPS, 0, c)
    }

    fn clear_uav(&self, r: &mut Rng, i: usize, full: bool) -> (Vec<u8>, Access) {
        let w = &self.w.res[i];
        let mut c: m4dx_cmd_clear_uav = zero();
        let v = r.next(1 << 30);
        if w.kind == Kind::Buffer {
            let part = if full || r.one_in(2) { 0 } else { 1 };
            (c.buffer_va, c.buffer_size, c.values, c.comp) = (w.va + part * BYTES / 2, BYTES >> part, [v; 4], M4DX_CLEAR_UINT);
        } else {
            (c.texture, c.view_id, c.comp, c.view_type) = (w.handle, w.id, M4DX_CLEAR_FLOAT, M4DX_VIEW_2D);
            c.values = [0.0f32, 1.0, (v % 2) as f32, 1.0].map(f32::to_bits);
            if r.one_in(3) {
                (c.x, c.y, c.rect_w, c.rect_h) = (8, 4, 32, 32);
            }
        }
        (cmd(M4DX_OP_CLEAR_UAV, 0, c), Access { who: Who::Own, ..self.acc(i, Who::Own, true) })
    }

    fn indirect(&self, kind: u32, max: u32, counted: bool, acc: &mut Vec<Access>, text: &mut String, who: Who) -> Vec<u8> {
        let mut c: m4dx_cmd_execute_indirect = zero();
        (c.args, c.kind, c.stride, c.max_count) = (self.w.res[ARGS].handle, kind, 20, max);
        if counted {
            (c.count_buffer, c.count_offset) = (c.args, 240);
            *text += " counted";
            let own = REWRITTEN + self.items.len() as u32;
            acc.push(self.acc(ARGS, Who::Own, false));
            acc.push(Access { mem: own, lo: 0, hi: 1, who: Who::Own, write: true });
            acc.push(Access { mem: own, lo: 0, hi: 1, who, write: false });
        } else {
            acc.push(self.acc(ARGS, who, false));
        }
        cmd(M4DX_OP_EXECUTE_INDIRECT, 0, c)
    }

    #[allow(clippy::too_many_arguments)]
    fn outputs(&mut self, r: &mut Rng, p: &mut Params, used: &mut Vec<usize>, who: Who, acc: &mut Vec<Access>, text: &mut String, buffers: &[usize], textures: &[usize], must: bool) {
        let rmw = r.one_in(3);
        for k in 0..2 {
            let all: Vec<usize> = buffers.iter().chain(textures).copied().filter(|i| !used.contains(i)).collect();
            if all.is_empty() || !(k == 0 && must || r.one_in(2)) {
                continue;
            }
            let i = r.pick(&all);
            let res = &self.w.res[i];
            if res.kind == Kind::Buffer {
                self.need(r, i, 8, rmw, true);
                p.ob[p.obn as usize] = res.va;
                p.obn += 1;
                p.rmw = rmw as u32;
            } else if p.otn == 0 {
                self.need(r, i, 8, false, true);
                (p.ot, p.otn) = (res.id, 1);
            } else {
                continue;
            }
            used.push(i);
            *text += &format!(" writes {}{}", res.name, if rmw { "*" } else { "" });
            acc.push(self.acc(i, who, true));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn inputs(&mut self, r: &mut Rng, p: &mut Params, used: &mut Vec<usize>, who: Who, state: u32, acc: &mut Vec<Access>, text: &mut String, buffers: &[usize], textures: &[usize]) {
        for _ in 0..2 {
            let full = p.ibn == 2;
            let all: Vec<usize> = buffers.iter().filter(|_| !full).chain(textures).copied().chain([DEPTH]).filter(|i| !used.contains(i)).collect();
            if all.is_empty() || r.one_in(3) {
                continue;
            }
            let i = r.pick(&all);
            let res = &self.w.res[i];
            let mut cb = false;
            match res.kind {
                Kind::Buffer => {
                    cb = r.one_in(3);
                    p.ib[p.ibn as usize] = res.va;
                    p.ibn += 1;
                }
                Kind::Depth => (p.dt, p.dn) = (res.id, 1),
                _ => {
                    p.it[p.itn as usize] = res.id;
                    p.itn += 1;
                }
            }
            self.need(r, i, if cb { 0x1 } else { state }, true, false);
            used.push(i);
            *text += &format!(" reads {}{}", res.name, if cb { " (CBV)" } else { "" });
            acc.push(self.acc(i, who, false));
        }
    }
}

/// The program's items, its parameter blocks and which resources have contents at the end.
struct Lowered {
    items: Vec<Item>,
    params: Vec<(usize, Params)>,
    live: Vec<bool>,
}

fn lower(w: &World, p: &Program) -> Lowered {
    let mut l = Lower::new(w, p);
    for (n, op) in p.ops.iter().enumerate() {
        l.op(n, *op);
    }
    Lowered { live: l.st.iter().map(|s| s.live).collect(), items: l.items, params: l.params }
}

impl Lowered {
    /// Calls of lists of item numbers.
    fn calls(&self) -> Vec<Vec<Vec<usize>>> {
        let mut v = vec![vec![Vec::new()]];
        for (i, it) in self.items.iter().enumerate() {
            match it.split {
                Some(K::Call) => v.push(vec![Vec::new()]),
                Some(_) => v.last_mut().unwrap().push(Vec::new()),
                None => v.last_mut().unwrap().last_mut().unwrap().push(i),
            }
        }
        v.iter_mut().for_each(|c| c.retain(|l| !l.is_empty()));
        v.retain(|c| !c.is_empty());
        v
    }

    fn text(&self) -> String {
        self.items.iter().map(|i| format!("    {}\n", i.text)).collect()
    }
}

/// Takes operations out of a failing program while it still fails.
fn reduce(p: &Program, fails: &mut dyn FnMut(&Program) -> bool) -> Program {
    let mut p = p.clone();
    let mut size = p.ops.len() / 2;
    while size > 0 {
        let mut i = 0;
        while i < p.ops.len() {
            let mut q = p.clone();
            q.ops.drain(i..(i + size).min(q.ops.len()));
            if fails(&q) {
                p = q;
            } else {
                i += size;
            }
        }
        size /= 2;
    }
    p
}

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

// ---- order, without the GPU ----

/// Encodes every call of the program, without committing, and checks the order of its commands. The missing orders,
/// each as (text, signature).
fn unordered(w: &World, ctx: &mut EncodeContext, l: &Lowered) -> Vec<(String, String)> {
    unordered_digest(w, ctx, l, &mut 0, None)
}

fn unordered_digest(w: &World, ctx: &mut EncodeContext, l: &Lowered, digest: &mut u64, mut power: Option<&mut trace::Power>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for call in l.calls() {
        let mut map = Vec::new();
        let lists: Vec<Vec<u8>> = call
            .iter()
            .map(|list| {
                let mut b = Vec::new();
                for &i in list {
                    let mut rest = &l.items[i].bytes[..];
                    while !rest.is_empty() {
                        map.push(i);
                        rest = &rest[read::<m4dx_cmd_header>(rest).unwrap().size as usize..];
                    }
                    b.extend_from_slice(&l.items[i].bytes);
                }
                b
            })
            .collect();
        let lists: Vec<&[u8]> = lists.iter().map(|l| &l[..]).collect();
        let ecl = crate::discard::Ecl { scan: crate::discard::Scan::build(&lists), ..Default::default() };
        trace::start();
        // Nothing is committed, so upload memory may be reused at once (done = retire): with a later `retire` every program
        // would keep its megabytes until the GPU runs out of memory.
        let r = objc2::rc::autoreleasepool(|_| ctx.encode_lists(&lists, (1, 1), Some(SyncTail::default()), Some(ecl), true));
        let events = trace::stop();
        assert!(r.is_ok(), "encode: {:?}", r.err());
        *digest = trace::digest(&events, *digest);
        let find = |mtl: usize| w.res.iter().find(|r| r.mtl == mtl).map(|r| r.mem as u32).or((mtl == &*w.query.1.mtl.0 as *const _ as *const u8 as usize).then_some(QUERIES));
        let accesses = |i: usize| &l.items[i].accesses;
        let checked = trace::check(&events, &map, &accesses, &find);
        // The check follows the vertex stage; emulated pipelines run the same work in the object and mesh stages, so every
        // barrier must name all three or none.
        for e in &events {
            if let trace::Ev::Queue(a, b) | trace::Ev::Producer(a, b) | trace::Ev::Encoder(a, b) = e {
                for s in [a, b] {
                    let geometry = MTLStages::Vertex | MTLStages::Object | MTLStages::Mesh;
                    assert!(s.contains(geometry) || !s.intersects(geometry), "{s:?} splits the vertex-side stages");
                }
            }
        }
        // The check is blind to a Metal call `trace` doesn't wrap: everything a command touches must have been seen
        // (attachments always count as written; clears of targets may be merged or deferred).
        for &i in call.iter().flatten() {
            let it = &l.items[i];
            for (mem, write) in it.copies.iter().copied().chain(it.accesses.iter().map(|a| (a.mem, a.write))) {
                assert!(checked.seen.iter().any(|s| s.0 == i && s.1 == mem && (s.2 || !write)), "{} on memory {mem} isn't in the recorded Metal calls\n{}", it.text, l.text());
            }
        }
        if let Some(t) = power.as_deref_mut() {
            trace::needed(&events, &map, &accesses, &find, t);
        }
        for f in checked.faults {
            let name = |i: usize| l.items[i].text.split_once(": ").map_or("?", |t| t.1).split(' ').next().unwrap().to_string();
            let mem = w.res.iter().find(|r| r.mem as u32 == f.mem).map_or(format!("memory {}", f.mem), |r| r.name.trim_end_matches(char::is_numeric).to_string());
            let sig = format!("{} {} -> {} {} on {mem}", name(f.a.0), f.a.1, name(f.b.0), f.b.1);
            out.push((format!("{} ({}) not before {} ({}) on {mem}", l.items[f.a.0].text, f.a.1, l.items[f.b.0].text, f.b.1), sig));
        }
    }
    out
}

/// All four switches on: every order must be there.
#[test]
fn sync_fuzz_order() {
    all_ordered(env("FUZZ_VERTEX", 0));
}

/// Programs whose vertex shaders read and write UAVs (Program::vertex).
#[test]
fn sync_fuzz_order_vertex() {
    all_ordered(1);
}

/// The same for what vertex shaders write and later ones read as constant buffers (Program::constant).
#[test]
fn sync_fuzz_order_constant() {
    all_ordered(2);
}

/// Two programs of these kinds, rare finds of the random check: without the fix each lacks an order inside a pass, with every switch on.
/// - a vertex shader reads B, B goes to COMMON (from which a buffer is promoted to UNORDERED_ACCESS), a vertex shader writes B;
/// - a pixel shader reads a UAV, another resource's transition stays pending in the pass, UAV barrier, a pixel shader writes the UAV.
/// If the generator changes, the same seeds are other programs: find some again with the fix taken out (`uav_writable`, `keep_war` at `hold`).
#[test]
fn sync_fuzz_order_in_pass() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let _on = Switches::on();
    let Some(w) = World::new() else { return eprintln!("no Metal device") };
    let mut ctx = EncodeContext::create(&w.device).unwrap();
    trace::install(&w.device);
    for (vertex, seed) in [(1, 130010), (2, 8945)] {
        let l = lower(&w, &random(seed, 24, 0, vertex));
        let bad = unordered(&w, &mut ctx, &l);
        assert!(bad.is_empty(), "seed {seed}: {}\n{}", bad[0].0, l.text());
    }
}

/// All three sets with passes that go on over timestamps and ExecuteIndirects (M4DX_TS_MERGE=pass, M4DX_EI_CARRY=1) and a
/// timestamp around most commands. Only the switches the guard asks for are on (JOIN_NEEDS): one missing there shows as a missing order.
/// Fails too when nothing was joined: then it tested nothing.
#[test]
fn sync_fuzz_order_joined() {
    joined(Joined::on);
}

/// The same with M4DX_TS_MERGE=auto.
#[test]
fn sync_fuzz_order_joined_auto() {
    joined(Joined::auto);
}

fn joined(on: fn() -> Joined) {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    if World::new().is_none() {
        return eprintln!("no Metal device");
    }
    for vertex in 0..3 {
        let _on = on();
        let failing = order(env("FUZZ_RUNS", 3000), true, vertex);
        let (joins, held) = JOINS.get();
        println!("set {vertex}: {joins} passes went on with an ExecuteIndirect, {held} timestamps held in a pass");
        assert!(failing.is_empty(), "set {vertex}: {} programs with a missing order", failing.len());
        // The constant-buffer programs (2) have no indirect draws (Program::constant): only timestamps can join there.
        assert!((joins > 0 || vertex == 2) && held > 0, "set {vertex}: nothing joined ({joins}) or held ({held}): the test tests nothing");
    }
}

/// M4DX_GUESS_UNUSED: wherever `ChunkIn::differs_unused` takes a wrong start state for a right one, the rest of the call gets the same
/// passes and barriers from both, and so do the chunks after it.
#[test]
fn guess_unused_encodes_the_same() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(w) = World::new() else { return eprintln!("no Metal device") };
    let _on = Switches::on();
    let mut ctx = EncodeContext::create(&w.device).unwrap();
    trace::install(&w.device);
    let mut encode = |lists: &[&[u8]], start: &ChunkIn, last: bool| {
        let ecl = crate::discard::Ecl { undef: start.undef.clone(), scan: crate::discard::Scan::build(lists), ..Default::default() };
        trace::start();
        let r = objc2::rc::autoreleasepool(|_| ctx.encode_lists(lists, (1, 1), start.tail.clone(), Some(ecl), last).map(|r| r.2));
        let d = trace::digest(&trace::stop(), 0);
        (d, r.expect("encode"))
    };
    // Wrong guesses taken and refused, refused ones that do encode something else, chunks after a taken one.
    let (mut taken, mut refused, mut other, mut chained) = (0, 0, 0, 0);
    for seed in 1..=env("FUZZ_RUNS", 3000) {
        let mut rng = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut roll = |n: u64| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng % n
        };
        let l = lower(&w, &random(seed, 24, 0, seed % 3));
        for call in l.calls() {
            let lists: Vec<Vec<u8>> = call.iter().map(|list| list.iter().flat_map(|&i| l.items[i].bytes.iter().copied()).collect()).collect();
            let lists: Vec<&[u8]> = lists.iter().map(|l| &l[..]).collect();
            if lists.len() < 2 {
                continue;
            }
            let k = 1 + roll(lists.len() as u64 - 1) as usize;
            let (_, out) = encode(&lists[..k], &ChunkIn { tail: Some(SyncTail::default()), undef: Default::default() }, false);
            if out.carried {
                continue;
            }
            let real = ChunkIn { tail: out.tail, undef: out.undef };
            // The guess: entries of the real state lost, others added, for textures of the program or ones it never had.
            let mut guess = real.clone();
            let t = guess.tail.as_mut().unwrap();
            t.attachments.retain(|_| roll(3) != 0);
            t.unmet.retain(|_| roll(3) != 0);
            for _ in 0..1 + roll(3) {
                let h = if roll(2) == 0 { 0x7_0000_0000 + roll(1000) * 16 } else { NAMED.with_borrow(|n| if n.is_empty() { 1 } else { n[roll(n.len() as u64) as usize] }) };
                let some = [MTLStages::Fragment, MTLStages::Dispatch, MTLStages::Blit, Sync::SHADERS];
                if roll(2) == 0 {
                    if !t.attachments.contains(&h) {
                        t.attachments.push(h);
                    }
                } else if !t.unmet.iter().any(|u| u.resource == h) {
                    t.unmet.push(Unmet { resource: h, after: some[roll(4) as usize], before: some[roll(4) as usize], taken: MTLStages::empty(), here: MTLStages::empty(), readers: MTLStages::empty() });
                }
            }
            // Handles for later guesses: what this call's states held.
            NAMED.with_borrow_mut(|n| {
                let r = real.tail.as_ref().unwrap();
                n.extend(r.attachments.iter().copied().chain(r.unmet.iter().map(|u| u.resource)).filter(|h| *h != 0));
                let extra = n.len().saturating_sub(64);
                n.drain(..extra);
            });
            if real == guess {
                continue;
            }
            let rest = &lists[k..];
            let ((a, _), (b, _)) = (encode(rest, &real, true), encode(rest, &guess, true));
            if !real.differs_unused(&guess, rest) {
                refused += 1;
                other += (a != b) as u32;
                continue;
            }
            taken += 1;
            assert_eq!(a, b, "seed {seed}: cut {k}\n{}", l.text());
            // The next cut of the same call: its start states differ in nothing used either.
            if rest.len() > 1 {
                let m = 1 + roll(rest.len() as u64 - 1) as usize;
                let ((_, x), (_, y)) = (encode(&rest[..m], &real, false), encode(&rest[..m], &guess, false));
                assert_eq!(x.carried, y.carried);
                let (x, y) = (ChunkIn { tail: x.tail, undef: x.undef }, ChunkIn { tail: y.tail, undef: y.undef });
                assert!(x == y || x.differs_unused(&y, &rest[m..]), "seed {seed}: cuts {k}, {}\n{}", k + m, l.text());
                chained += 1;
            }
        }
    }
    println!("wrong guesses: {taken} taken, {refused} refused ({other} would have encoded something else), {chained} followed by another cut");
    assert!(taken > 100 && other > 100 && chained > 20, "the test tests too little");
}

thread_local! {
    /// `guess_unused_encodes_the_same`: resource handles seen lately.
    static NAMED: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Every switch in JOIN_NEEDS is needed: without it the guard says no, and joined passes lack orders. (M4DX_ECL_WIDE is about waits between
/// calls, which this check doesn't see: only the guard is tested.)
#[test]
fn sync_fuzz_order_joined_needs() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    if World::new().is_none() {
        return eprintln!("no Metal device");
    }
    for (name, on) in JOIN_NEEDS {
        let _on = Joined::without(name);
        if on() {
            println!("{name}: set in the environment, not tested");
            continue;
        }
        assert!(!joining_is_safe(), "{name}: the guard lets passes join without it");
        if name != "M4DX_ECL_WIDE" {
            let n = order(3000, false, 0).len();
            println!("without {name}: {n} of 3000 programs lack an order");
            assert!(n > 0, "without {name} nothing is missing: is it needed?");
        }
    }
    let _on = Joined::on();
    assert!(joining_is_safe());
    // No random program shows this one: Artisan's recorded frames did (research/timestamp_pass.md).
    assert!(JOIN_NEEDS.iter().any(|n| n.0 == "M4DX_ECL_WIDE"), "the guard doesn't ask for M4DX_ECL_WIDE");
}

fn random(seed: u64, ops: u64, spin: u32, vertex: u64) -> Program {
    let p = Program::random(seed, ops as u32, spin);
    match vertex {
        0 => p,
        1 => p.vertex(),
        _ => p.constant(),
    }
}

fn all_ordered(vertex: u64) {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let _on = (env("FUZZ_ENV", 0) == 0).then(Switches::on);
    let set = |k: &str, v: &str| std::env::var(k).is_ok_and(|x| x.trim() == v);
    assert!(
        !(set("M4DX_EI_CARRY", "1") || set("M4DX_TS_MERGE", "pass") || set("M4DX_TS_MERGE", "auto")) || joining_is_safe(),
        "M4DX_EI_CARRY / M4DX_TS_MERGE=pass or auto asked for but left off: set every switch in JOIN_NEEDS too, or run sync_fuzz_order_joined"
    );
    let failing = order(env("FUZZ_RUNS", 3000), true, vertex);
    assert!(failing.is_empty(), "{} programs with a missing order", failing.len());
}

/// The shipped defaults, without this file's own switches: no program lacks an order. (353 did until 2026-12-26, when the wait fixes became
/// the default: research/lost_waits.md.)
#[test]
fn sync_fuzz_order_default() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    if env("FUZZ_ENV", 0) != 0 || env("FUZZ_TS", 0) != 0 || !(copy_tail() && sync_chain() && pass_war() && inpass_split()) || env("FUZZ_DOC", 0) != 0 {
        return println!("skipped: not the shipped defaults");
    }
    let known = order(3000, false, 0).len();
    println!("{known} of 3000 programs lack an order with the defaults");
    assert_eq!(known, 0, "a wait was lost in the default encoding");
}
/// The seeds of the programs with a missing order.
fn order(runs: u64, reduced: bool, vertex: u64) -> Vec<u64> {
    let Some(w) = World::new() else {
        eprintln!("no Metal device");
        return Vec::new();
    };
    let mut ctx = EncodeContext::create(&w.device).unwrap();
    trace::install(&w.device);
    let (first, ops) = if reduced { (env("FUZZ_SEED", 1), env("FUZZ_OPS", 24)) } else { (1, 24) };
    let spin = env("FUZZ_SPIN", 0) as u32;
    let (mut commands, mut pairs, mut failing, mut digest) = (0, 0, Vec::new(), 0);
    // By signature: (programs, the shortest one, its first missing order).
    let mut found: BTreeMap<String, (u32, Program, String)> = BTreeMap::new();
    for seed in first..first + runs {
        let p = random(seed, ops, if reduced { spin } else { 0 }, vertex);
        let (l, before) = (lower(&w, &p), trace::pairs());
        if env("FUZZ_PRINT", 0) != 0 {
            println!("seed {seed}\n{}", l.text());
        }
        let bad = unordered_digest(&w, &mut ctx, &l, &mut digest, None);
        commands += l.items.iter().filter(|i| !i.barrier && i.split.is_none()).count();
        pairs += trace::pairs() - before;
        if bad.is_empty() {
            continue;
        }
        failing.push(seed);
        if env("FUZZ_LIST", 0) != 0 {
            println!("failing seed {seed}: {} missing", bad.len());
            bad.iter().for_each(|b| println!("  {seed} {}", b.0));
        }
        if reduced && found.values().map(|f| f.0).sum::<u32>() < env("FUZZ_REDUCE", 200) as u32 {
            let p = reduce(&p, &mut |q| !unordered(&w, &mut ctx, &lower(&w, q)).is_empty());
            let (text, sig) = unordered(&w, &mut ctx, &lower(&w, &p)).remove(0);
            let e = found.entry(sig).or_insert_with(|| (0, p.clone(), format!("seed {seed}: {text}")));
            e.0 += 1;
            if p.ops.len() < e.1.ops.len() {
                (e.1, e.2) = (p, format!("seed {seed}: {text}"));
            }
        }
    }
    let mut v: Vec<_> = found.into_iter().collect();
    v.sort_by_key(|(_, f)| std::cmp::Reverse(f.0));
    println!("{runs} programs, {commands} commands, {pairs} pairs of commands that need an order: {} programs with one missing; encoding {digest:016x}", failing.len());
    for (sig, (n, p, text)) in v.iter().take(env("FUZZ_SHOW", 12) as usize) {
        println!("{n} x {sig}\n  {text}\n{}", lower(&w, p).text());
    }
    failing
}

/// The check itself: takes each barrier M4DX encoded out of the recording and looks whether `check` notices.
/// A barrier it doesn't notice is redundant in that program, or the check is blind to it.
#[test]
fn sync_fuzz_power() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let _on = Switches::on();
    let Some(w) = World::new() else { return eprintln!("no Metal device") };
    let mut ctx = EncodeContext::create(&w.device).unwrap();
    trace::install(&w.device);
    let mut power = trace::Power::new();
    let first = env("FUZZ_SEED", 1);
    for seed in first..first + env("FUZZ_RUNS", 300) {
        let l = lower(&w, &random(seed, env("FUZZ_OPS", 24), 0, env("FUZZ_VERTEX", 0)));
        unordered_digest(&w, &mut ctx, &l, &mut 0, Some(&mut power));
    }
    for ((kind, after, before), (n, all)) in &power {
        println!("{n:6} of {all:6} caught when taken out: {kind} {after:x} -> {before:x}");
    }
    for kind in ["queue", "producer", "encoder"] {
        let n: u32 = power.iter().filter(|(k, _)| k.0 == kind).map(|(_, v)| v.0).sum();
        assert!(n > 0, "no {kind} barrier is ever noticed");
    }
}

// ---- contents, on the GPU ----

/// Sets M4DX_BARRIERS=always for this process while it lives.
struct Serial;

impl Serial {
    fn on() -> Serial {
        // These read the barrier mode once: before it changes.
        enc_fold();
        TEST_SERIAL.store(true, Relaxed);
        Serial
    }
}

impl Drop for Serial {
    fn drop(&mut self) {
        TEST_SERIAL.store(false, Relaxed);
    }
}

impl World {
    fn submit(&self, q: &Queue, lists: &[Vec<u8>]) {
        let lists: Vec<m4dx_cmd_list> = lists.iter().map(|l| m4dx_cmd_list { data: l.as_ptr() as u64, size: l.len() as u64, enc: 0 }).collect();
        objc2::rc::autoreleasepool(|_| q.submit_lists(&lists, true)).expect("submit");
    }

    fn idle(&self) {
        for q in [&self.q, &self.side] {
            assert!(q.wait_idle(&q.lock_now()), "GPU timeout or error: stop and look at the log");
        }
    }

    /// Every resource in its first state, with the same contents every time.
    fn reset(&self) {
        let _s = Serial::on();
        let mut l = transition(0, 0, 0, 0);
        for r in &self.res {
            if r.name.ends_with('1') && r.twin.is_some() {
                continue;
            }
            match r.kind {
                Kind::Buffer | Kind::Args => {
                    let mut c: m4dx_cmd_clear_uav = zero();
                    (c.buffer_va, c.buffer_size, c.values, c.comp) = (r.va, if r.kind == Kind::Args { 256 } else { BYTES }, [if r.kind == Kind::Args { 0 } else { 0x1234_5678 }; 4], M4DX_CLEAR_UINT);
                    l.extend(cmd(M4DX_OP_CLEAR_UAV, 0, c));
                }
                Kind::Colour | Kind::Msaa => {
                    let mut c: m4dx_cmd_clear_rtv = zero();
                    (c.texture, c.dxgi_format, c.rgba) = (r.handle, 28, [0.0, 0.5, 0.75, 1.0]);
                    l.extend(cmd(M4DX_OP_CLEAR_RTV, 0, c));
                }
                Kind::Depth => {
                    let mut c: m4dx_cmd_clear_dsv = zero();
                    (c.texture, c.depth, c.flags) = (r.handle, 0.75, 1);
                    l.extend(cmd(M4DX_OP_CLEAR_DSV, 0, c));
                }
            }
        }
        self.submit(&self.q, &[l]);
        self.idle();
    }

    /// The contents of every resource, by resource.
    fn contents(&self, live: &[bool]) -> Vec<Vec<u32>> {
        let _s = Serial::on();
        let mut l = Vec::new();
        for (i, r) in self.res.iter().enumerate() {
            let at = i as u64 * BYTES;
            match r.kind {
                _ if !live[i] => {}
                Kind::Msaa => {}
                Kind::Buffer | Kind::Args => {
                    let mut c: m4dx_cmd_copy_buffer = zero();
                    (c.dst, c.dst_offset, c.src, c.size) = (self.readback.0, at, r.handle, if r.kind == Kind::Args { 256 } else { BYTES });
                    l.extend(cmd(M4DX_OP_COPY_BUFFER, 0, c));
                }
                _ => {
                    let mut c: m4dx_cmd_copy_buffer_to_texture = zero();
                    (c.src, c.src_offset, c.dst, c.row_pitch, c.rows_per_image, c.w, c.hgt, c.d) = (self.readback.0, at, r.handle, SIZE * 4, SIZE, SIZE, SIZE, 1);
                    l.extend(cmd(M4DX_OP_COPY_TEXTURE_TO_BUFFER, 0, c));
                }
            }
        }
        unsafe { std::ptr::write_bytes(self.readback.1.cpu_ptr as *mut u8, 0, self.res.len() * BYTES as usize) };
        self.submit(&self.q, &[l]);
        self.idle();
        let all = unsafe { std::slice::from_raw_parts(self.readback.1.cpu_ptr as *const u32, self.res.len() * N as usize) };
        all.chunks(N as usize).map(|c| c.to_vec()).collect()
    }

    fn write_params(&self, l: &Lowered) {
        for (n, p) in &l.params {
            unsafe { std::ptr::write_unaligned((self.params.cpu_ptr + *n as u64 * SLOT) as *mut Params, *p) };
        }
    }

    /// One command at a time.
    fn serial(&self, l: &Lowered) -> Vec<Vec<u32>> {
        self.reset();
        self.write_params(l);
        {
            let _s = Serial::on();
            for it in l.items.iter().filter(|i| i.split.is_none() && !i.bytes.is_empty()) {
                self.submit(&self.q, std::slice::from_ref(&it.bytes));
                self.idle();
            }
        }
        self.contents(&l.live)
    }

    /// As the application would submit it. `queues`: calls alternate between two queues, ordered by a fence.
    fn run(&self, l: &Lowered, queues: bool) -> Vec<Vec<u32>> {
        self.reset();
        self.write_params(l);
        for (n, call) in l.calls().iter().enumerate() {
            let lists: Vec<Vec<u8>> = call.iter().map(|list| list.iter().flat_map(|&i| l.items[i].bytes.clone()).collect()).collect();
            let q = if queues && n % 2 == 1 { &self.side } else { &self.q };
            if queues && n > 0 {
                let (other, v) = (if n % 2 == 1 { &self.q } else { &self.side }, self.fence_at.get() + 1);
                self.fence_at.set(v);
                other.signal_locked(&mut other.lock_now(), &self.fence, v);
                let ev = self.fence.event();
                q.wait_gpu(&mut q.lock_now(), &self.fence, &ev, v);
            }
            self.submit(q, &lists);
        }
        self.idle();
        self.contents(&l.live)
    }

    fn differs(&self, a: &[Vec<u32>], b: &[Vec<u32>]) -> Option<String> {
        let v: Vec<String> = (0..a.len()).filter(|&i| a[i] != b[i]).map(|i| format!("{} ({} of {N} words)", self.res[i].name, a[i].iter().zip(&b[i]).filter(|(x, y)| x != y).count())).collect();
        (!v.is_empty()).then(|| v.join(", "))
    }
}

#[test]
#[ignore = "commits GPU work"]
fn sync_fuzz_gpu() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(w) = World::new() else { return eprintln!("no Metal device") };
    let mut ctx = EncodeContext::create(&w.device).unwrap();
    trace::install(&w.device);
    let (first, runs, ops, repeat) = (env("FUZZ_SEED", 1), env("FUZZ_RUNS", 300), env("FUZZ_OPS", 24), env("FUZZ_REPEAT", 3));
    let spin = env("FUZZ_SPIN", 400) as u32;
    let until = std::time::Instant::now() + std::time::Duration::from_secs(env("FUZZ_SECONDS", 90));
    let (mut done, mut wrong, mut both, mut unstable, mut shown, mut missing) = (0, 0, 0, 0, 0, 0);
    for seed in first..first + runs {
        if std::time::Instant::now() > until {
            break;
        }
        // Everything the test uses is made once or reused after each program: growth is a mistake of the test.
        let mb = w.device.mtl.currentAllocatedSize() >> 20;
        assert!(mb < 512, "seed {seed}: {mb} MB allocated, stopped before the GPU runs out of memory");
        let p = random(seed, ops, spin, env("FUZZ_VERTEX", 0));
        let queues = seed % 4 == 0;
        let l = lower(&w, &p);
        let ordered = unordered(&w, &mut ctx, &l).is_empty();
        // Wrong indirect arguments could be a huge dispatch: such programs only run with every order in place.
        if !ordered && p.ops.iter().any(|o| matches!(o.k, K::WriteArgs | K::IndirectDispatch | K::IndirectDraw)) || ordered && env("FUZZ_MISSING", 0) != 0 {
            continue;
        }
        missing += !ordered as u32;
        let good = w.serial(&l);
        done += 1;
        if let Some(d) = w.differs(&good, &w.serial(&l)) {
            unstable += 1;
            println!("seed {seed}: the serialised run itself isn't stable: {d}\n{}", l.text());
            continue;
        }
        let bad: Vec<String> = (0..repeat).filter_map(|_| w.differs(&good, &w.run(&l, queues))).collect();
        if bad.is_empty() {
            continue;
        }
        wrong += 1;
        both += !ordered as u32;
        println!("seed {seed}: {} of {repeat} runs wrong, {}: {}", bad.len(), if ordered { "all orders encoded" } else { "an order is missing" }, bad[0]);
        // Reduce those the order check doesn't explain.
        if shown < env("FUZZ_SHOW", 3) && (ordered || env("FUZZ_ALL", 0) != 0) {
            shown += 1;
            let mut fails = |q: &Program| {
                let l = lower(&w, q);
                let good = w.serial(&l);
                (0..repeat * 3).any(|_| w.differs(&good, &w.run(&l, queues)).is_some())
            };
            let p = reduce(&p, &mut fails);
            let l = lower(&w, &p);
            let good = w.serial(&l);
            let bad: Vec<String> = (0..50).filter_map(|_| w.differs(&good, &w.run(&l, queues))).collect();
            println!("  reduced: {} of 50 wrong ({:?}), queues {queues}\n{}", bad.len(), bad.first(), l.text());
        }
    }
    println!("{done} programs x {repeat}: {wrong} with other contents than the serialised run, {both} of them with a missing order (of {missing} such programs); {unstable} unstable; {} MB allocated at the end", w.device.mtl.currentAllocatedSize() >> 20);
    assert!(wrong == 0 && unstable == 0);
}

/// Two draws of one pass, the second reading what the first wrote as a UAV at another pixel, the transition between
/// them encoded inside the pass (Sync::in_pass: queue barrier and Fragment -> Fragment encoder barrier).
/// syncbench `ip` finds such a barrier without effect, inpasstest finds it works; here by sample count and draw length.
#[test]
#[ignore = "commits GPU work"]
fn sync_fuzz_in_pass() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(w) = World::new() else { return eprintln!("no Metal device") };
    let (b0, t0, runs) = (0, 6, env("FUZZ_RUNS", 50));
    let mut wrong = 0;
    for (samples, target) in [(1, 7), (4, MSAA)] {
        for spin in [0, 400, 2000] {
            let draw = |n: usize, p: Params, f: Flags| {
                unsafe { std::ptr::write_unaligned((w.params.cpu_ptr + n as u64 * SLOT) as *mut Params, p) };
                let mut c: m4dx_cmd_descriptor_heaps = zero();
                c.resource_heap_va = w.params.gpu_va + n as u64 * SLOT;
                let mut t: m4dx_cmd_set_render_targets = zero();
                t.count = 1;
                t.rt[0] = m4dx_rt_view { texture: w.res[target].handle, format: 28, mip: 0, slice: 0, slices: 1 };
                let mut s: m4dx_cmd_set_scissors = zero();
                s.count = 1;
                s.rect[0] = m4dx_rect { left: 0, top: 0, right: SIZE as _, bottom: SIZE as _ };
                let mut h: m4dx_cmd_set_handle = zero();
                h.handle = w.pipeline(1, false, samples, f);
                let mut d: m4dx_cmd_draw = zero();
                (d.vertex_count, d.instance_count) = (3, 1);
                [cmd(M4DX_OP_SET_DESCRIPTOR_HEAPS, 0, c), cmd(M4DX_OP_SET_RENDER_TARGETS, 0, t), cmd(M4DX_OP_SET_SCISSORS, 0, s), cmd(M4DX_OP_SET_PIPELINE, 0, h), cmd(M4DX_OP_DRAW, 0, d)].concat()
            };
            let (mut first, mut second): (Params, Params) = (zero(), zero());
            (first.seed, first.spin, first.obn, first.ob[0]) = (7, spin, 1, w.res[b0].va);
            (second.seed, second.ibn, second.ib[0]) = (9, 1, w.res[b0].va);
            let known = Flags { known: true, ..Default::default() };
            // The colours it drew: as they are, or resolved.
            let out = if samples == 1 {
                let mut c: m4dx_cmd_copy_texture = zero();
                (c.src, c.dst) = (w.res[target].handle, w.res[t0].handle);
                [transition(c.src, 4, 0x800, 0), transition(c.dst, 4, 0x400, 0), cmd(M4DX_OP_COPY_TEXTURE, 0, c)].concat()
            } else {
                let mut c: m4dx_cmd_resolve = zero();
                (c.src, c.dst, c.format) = (w.res[target].handle, w.res[t0].handle, 28);
                [transition(c.src, 4, 0x2000, 0), transition(c.dst, 4, 0x1000, 0), cmd(M4DX_OP_RESOLVE, 0, c)].concat()
            };
            let parts = [draw(0, first, Flags { ps_uav: true, ..known }), transition(w.res[b0].handle, 8, 0x80, 0), draw(1, second, known), out];
            let live: Vec<bool> = w.res.iter().map(|r| r.name == "T0").collect();
            w.reset();
            {
                let _s = Serial::on();
                parts.iter().for_each(|p| {
                    w.submit(&w.q, std::slice::from_ref(p));
                    w.idle();
                });
            }
            let good = w.contents(&live);
            let (mut bad, mut most) = (0, 0);
            for _ in 0..runs {
                w.reset();
                w.submit(&w.q, &[parts.concat()]);
                w.idle();
                let n = w.contents(&live)[t0].iter().zip(&good[t0]).filter(|(a, b)| a != b).count();
                bad += (n > 0) as u32;
                most = most.max(n);
            }
            wrong += bad;
            println!("{samples} sample(s), first draw's loop {spin:4}: {bad} of {runs} wrong, at most {most} of {N} pixels");
        }
    }
    println!("{wrong} wrong in all (M4DX_INPASS_SPLIT {})", inpass_split() as u8);
}
