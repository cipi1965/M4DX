// SPDX-License-Identifier: LGPL-3.0-or-later
//! M4DX_COPY_TAIL on the GPU: a list ends with a copy or another pass of M4DX's own, and the next list of the call
//! depends on work from before it. Each case has a slow writer, so a missing wait shows as old or mixed contents.
//!   cargo test --release --lib copy_tail_on_the_gpu -- --ignored --nocapture      (M4DX_COPY_TAIL=1: with the fix)
//!   TAIL_RUNS=<n> runs per case (default 100)
use super::*;
use crate::handles::{Object, into_handle};
use wire::*;

const SHADERS: &str = "
#include <metal_stdlib>
using namespace metal;
static uint spin(uint v, uint n) { for (uint i = 0; i < n; i++) v = v * 1664525 + 1013904223; return v; }
struct V { float4 p [[position]]; float4 c [[flat]]; };
static float4 corner(uint i) { return float4(i == 1 ? 3 : -1, i == 2 ? 3 : -1, 0, 1); }
// X: 0..N. Copies and readers put what they saw behind it.
constant uint N = 65536;
kernel void slow(device uint *x [[buffer(0)]], uint i [[thread_position_in_grid]]) { uint v = spin(i, 3000); x[i] = 7 | (v & 0x100); }
kernel void quick(device uint *x [[buffer(0)]], uint i [[thread_position_in_grid]]) { x[N + i] = x[N - 1 - i]; }
kernel void over(device uint *x [[buffer(0)]], uint i [[thread_position_in_grid]]) { x[N - 1 - i] = 9; }
vertex V vs_read(uint i [[vertex_id]], device const uint *x [[buffer(0)]]) {
    uint n = 0;
    for (uint k = 0; k < 64; k++) n += (x[N - 1 - k * 1000] & 7) == 7;
    return { corner(i), float4(n == 64, 0, 0, 1) };
}
vertex V vs(uint i [[vertex_id]]) { return { corner(i), float4(1, 0, 0, 1) }; }
// A few tiles take long: the next pass, if it doesn't wait, gets to them while they are still being drawn.
fragment float4 ps_slow(V v [[stage_in]]) { uint2 t = uint2(v.p.xy) / 32; uint n = spin(uint(v.p.x), (t.x * 7 + t.y * 13) % 16 == 0 ? 20000 : 1); return float4(0, 1, n == 1 ? 1 : 0, 1); }
fragment float4 ps_write(V v [[stage_in]], device uint *x [[buffer(0)]]) {
    uint i = uint(v.p.y) * 1024 + uint(v.p.x);
    if (i < N) x[i] = 7 | (spin(i, 100000) & 0x100);   // some ms: the next call is committed long before it ends
    return v.c;
}
fragment float4 ps(V v [[stage_in]]) { return v.c; }
// The scaler's output, by the texture id behind X: 64 texels must have the new picture (green; the one before was red).
struct Tex { texture2d<float> t; };
vertex V vs_scaled(uint i [[vertex_id]], device const uint *x [[buffer(0)]]) {
    device const Tex &o = *(device const Tex *)(x + 2 * N - 2);
    uint n = 0, w = o.t.get_width(), h = o.t.get_height();
    for (uint k = 0; k < 64; k++) { float4 c = o.t.read(uint2(w - 1 - k * w / 64, (k * 37 % 64) * h / 64)); n += c.g > 0.5 && c.r < 0.5; }
    return { corner(i), float4(n == 64, 0, 0, 1) };
}
// The colour target of the call before, by the texture id behind X: red where it has the new picture (green; the one before was red).
fragment float4 ps_tex(V v [[stage_in]], device const uint *x [[buffer(0)]]) {
    float4 c = (*(device const Tex *)(x + 2 * N - 2)).t.read(1023 - uint2(v.p.xy));
    return float4(c.g > 0.5 && c.r < 0.5, 0, 0, 1);
}
// One pass: a slow reader of X (7 everywhere: red), then a draw that writes 9 and paints nothing.
vertex V vs_late(uint i [[vertex_id]], device const uint *x [[buffer(0)]]) {
    uint n = spin(i, 200000) == 1, at = spin(i, 200000) & 1;
    for (uint k = 0; k < 64; k++) n += (x[N - 1 - k * 1000 - at] & 7) == 7;
    return { corner(i), float4(n >= 64, 0, 0, 1) };
}
vertex V vs_over(uint i [[vertex_id]], device uint *x [[buffer(0)]]) { for (uint k = i; k < N; k += 3) x[k] = 9; return { float4(2, 2, 0, 1), float4(0) }; }
fragment float4 ps_late(V v [[stage_in]], device const uint *x [[buffer(0)]]) {
    uint i = uint(v.p.y) * 1024 + uint(v.p.x), at = spin(i, 300) & 1;
    return float4((x[(N * 16 - 1 - i - at) % N] & 7) == 7, 0, 0, 1);
}
fragment float4 ps_see(V v [[stage_in]], device const uint *x [[buffer(0)]]) {
    uint i = uint(v.p.y) * 1024 + uint(v.p.x);
    return float4((x[(N * 16 - 1 - i) % N] & 7) == 7, 0, 0, 1);
}
// Depth: the picture before is 0.25, the new one 0.75, with a few slow tiles.
struct Depth { float d [[depth(any)]]; };
fragment Depth ps_depth_old(V v [[stage_in]]) { return { 0.25 }; }
fragment Depth ps_depth(V v [[stage_in]]) { uint2 t = uint2(v.p.xy) / 32; uint n = spin(uint(v.p.x), (t.x * 7 + t.y * 13) % 16 == 0 ? 20000 : 1); return { n == 1 ? 0.5 : 0.75 }; }
fragment float4 ps_see_depth(V v [[stage_in]], device const uint *x [[buffer(0)]]) {
    return float4((*(device const Tex *)(x + 2 * N - 2)).t.read(1023 - uint2(v.p.xy)).x == 0.75, 0, 0, 1);
}
fragment float4 ps_over(V v [[stage_in]], device uint *x [[buffer(0)]]) {
    uint i = uint(v.p.y) * 1024 + uint(v.p.x);
    if (i < N) x[i] = 9;
    discard_fragment();
    return 0;
}
";
const N: u32 = 65536;
const SIZE: u32 = 1024;

fn zero<T>() -> T {
    // SAFETY: only used for the wire's plain-data records.
    unsafe { std::mem::zeroed() }
}

fn cmd<T>(op: u32, mut v: T) -> Vec<u8> {
    let h = m4dx_cmd_header { op: op as _, flags: 0, size: size_of::<T>() as _ };
    unsafe {
        std::ptr::write_unaligned(&mut v as *mut T as *mut m4dx_cmd_header, h);
        std::slice::from_raw_parts(&v as *const T as *const u8, size_of::<T>()).to_vec()
    }
}

fn barrier(resource: u64, before: u32, after: u32) -> Vec<u8> {
    let mut c: m4dx_cmd_barrier = zero();
    (c.texture, c.state_before, c.state_after) = (resource, before, after);
    cmd(M4DX_OP_BARRIER, c)
}

fn copy(dst: u64, dst_offset: u64, src: u64, size: u64) -> Vec<u8> {
    let mut c: m4dx_cmd_copy_buffer = zero();
    (c.dst, c.dst_offset, c.src, c.size) = (dst, dst_offset, src, size);
    cmd(M4DX_OP_COPY_BUFFER, c)
}

fn heap(va: u64) -> Vec<u8> {
    let mut c: m4dx_cmd_descriptor_heaps = zero();
    c.resource_heap_va = va;
    cmd(M4DX_OP_SET_DESCRIPTOR_HEAPS, c)
}

#[test]
#[ignore = "commits GPU work"]
fn copy_tail_on_the_gpu() {
    on_the_gpu(Cases::Tail);
}

/// The barrier between two ExecuteCommandLists calls: what a call's pixel shaders wrote, the next call's vertex shader
/// reads (M4DX_ECL_WIDE=1: with the fix; research/lost_waits.md).
///   cargo test --release --lib ecl_barrier_on_the_gpu -- --ignored --nocapture
#[test]
#[ignore = "commits GPU work"]
fn ecl_barrier_on_the_gpu() {
    on_the_gpu(Cases::Calls);
}

/// Two draws of one pass, the first reads what the second writes (M4DX_PASS_WAR=1, M4DX_INPASS_SPLIT=1: with the fix).
///   cargo test --release --lib pass_war_on_the_gpu -- --ignored --nocapture
#[test]
#[ignore = "commits GPU work"]
fn pass_war_on_the_gpu() {
    on_the_gpu(Cases::Pass);
}

/// DLSS on Metal's scaler (upscale.rs): what was drawn before it, and what it wrote, read by a vertex shader after it. FX_TRACE=1 prints the
/// encoders and barriers, MetalFX's encoders among them.
///   cargo test --release --lib scaler_on_the_gpu -- --ignored --nocapture
#[test]
#[ignore = "commits GPU work"]
fn scaler_on_the_gpu() {
    on_the_gpu(Cases::Scaler);
}

/// The same lists, only encoded: what orders the scaler (upscale.rs), by Metal's documentation (research/lost_waits.md). Before it: `pre`'s first
/// queue barrier names every stage on both sides and also holds for later encoders, so nothing depends on `pre` having work. After it:
/// `post`'s producer barrier covers earlier encoders too, but without M4DX_ECL_WIDE=1 only their Dispatch and Blit work. MetalFX opens two compute
/// encoders, a machine learning one and a compute one (M2 Pro, macOS 27.2.1; not documented). This test notices if the last is no longer compute.
#[test]
fn scaler_barriers() {
    on_the_gpu(Cases::ScalerOffline);
}

/// M4DX_TS_MERGE=auto: two lists that draw with ExecuteIndirect share a pass only if a timestamp stands between the draws. Only encoded.
#[test]
fn join_only_at_a_timestamp() {
    on_the_gpu(Cases::JoinRule);
}

/// A list continues the previous one's render pass and reads what an earlier pass or dispatch of the call wrote: is the queue barrier in
/// the middle of the pass (Sync::carry_in) enough for it?
///   cargo test --release --lib carried_pass_on_the_gpu -- --ignored --nocapture
#[test]
#[ignore = "commits GPU work"]
fn carried_pass_on_the_gpu() {
    on_the_gpu(Cases::Carried);
}

/// A queue and textures for tests of the scaler's inputs.
struct Fx {
    device: Arc<Device>,
    q: Queue,
}

impl Fx {
    fn new() -> Option<Fx> {
        let device = Device::create().map(Arc::new)?;
        let q = Queue::create(&device).expect("queue");
        Some(Fx { device, q })
    }
    fn tex(&self, size: u32, format: u32, flags: u32) -> (Arc<crate::device::Texture>, u64) {
        let t = Arc::new(crate::device::Texture::create(&self.device, size, size, format, flags, 1, 1).expect("texture"));
        (t.clone(), into_handle(Object::Texture(t)))
    }
    fn upload(&self, t: u64, size: u32, px: &[u8]) -> Vec<u8> {
        let b = Arc::new(Buffer::create(&self.device, px.len() as u64, M4DX_HEAP_UPLOAD).expect("buffer"));
        unsafe { std::ptr::copy_nonoverlapping(px.as_ptr(), b.mtl.contents().as_ptr() as *mut u8, px.len()) };
        let mut c: m4dx_cmd_copy_buffer_to_texture = zero();
        (c.src, c.dst, c.row_pitch, c.rows_per_image, c.w, c.hgt, c.d) = (into_handle(Object::Buffer(b)), t, px.len() as u32 / size, size, size, size, 1);
        cmd(M4DX_OP_COPY_BUFFER_TO_TEXTURE, c)
    }
    fn submit(&self, l: &[Vec<u8>]) {
        let l = l.concat();
        let mut st = self.q.lock_now();
        self.device.commit_residency();
        let ecl = crate::discard::Ecl { scan: crate::discard::Scan::build(&[&l[..]]), ..Default::default() };
        self.q.encode_chunk_here(&mut st, &[&l[..]], false, Some(SyncTail::default()), Some(ecl), true).expect("submit");
    }
    fn wait(&self) {
        assert!(self.q.wait_idle(&self.q.lock_now()), "GPU timeout");
    }
    /// An upscale of `size` (still, no vectors) to twice that, with its output.
    fn upscale(&self, feature: u64, size: u32) -> (m4dx_cmd_upscale, Arc<crate::device::Texture>) {
        let mut c: m4dx_cmd_upscale = zero();
        let out = self.tex(2 * size, 28, M4DX_TEXTURE_UNORDERED);
        (c.feature, c.output) = (feature, out.1);
        c.color = self.tex(size, 28, M4DX_TEXTURE_RENDER_TARGET).1;
        c.depth = self.tex(size, 40, M4DX_TEXTURE_DEPTH_STENCIL).1;
        c.motion = self.tex(size, 34, M4DX_TEXTURE_RENDER_TARGET).1;
        (c.mv_scale_x, c.mv_scale_y, c.pre_exposure, c.flags) = (1.0, 1.0, 1.0, M4DX_UPSCALE_MV_LOW_RES);
        self.submit(&[self.upload(c.motion, size, &vec![0; (size * size * 4) as usize])]);
        self.wait();
        (c, out.0)
    }
    fn read(&self, t: &crate::device::Texture) -> Vec<u8> {
        let w = t.width as usize;
        self.device.debug_read_region(t, 0, 0, MTLOrigin { x: 0, y: 0, z: 0 }, MTLSize { width: w, height: w, depth: 1 }, w * 4, w).expect("read back")
    }
}

/// Dynamic resolution above the size the DLSS feature was created with: the whole picture is upscaled, not a corner of it.
///   cargo test --release --lib scaler_above_its_first_size_on_the_gpu -- --ignored --nocapture
#[test]
#[ignore = "commits GPU work"]
fn scaler_above_its_first_size_on_the_gpu() {
    const S: u32 = 256;
    let Some(fx) = Fx::new() else { return eprintln!("no Metal device") };
    let (mut c, out) = fx.upscale(910, S);
    // Created at 128, output 256; the textures are 256. Left half red, right half green, at 128 and then at 192.
    let small = fx.tex(S, 28, M4DX_TEXTURE_UNORDERED);
    (c.output, c.in_w, c.in_h, c.out_w, c.out_h) = (small.1, 128, 128, S, S);
    drop(out);
    for (content, frames) in [(128, 3), (192, 6)] {
        let px: Vec<u8> = (0..S * S).flat_map(|i| if i % S >= content || i / S >= content { [0, 0, 255, 255] } else if i % S < content / 2 { [255, 0, 0, 255] } else { [0, 255, 0, 255] }).collect();
        (c.content_w, c.content_h) = (content, content);
        for _ in 0..frames {
            fx.submit(&[fx.upload(c.color, S, &px), cmd(M4DX_OP_UPSCALE, c)]);
            fx.wait();
        }
        let got = fx.read(&small.0);
        let at = |x: usize| { let i = (100 * S as usize + x) * 4; [got[i], got[i + 1], got[i + 2]] };
        println!("{content} of 128: left {:?}, right of the middle {:?}, right {:?}", at(96), at(160), at(230));
        assert!(at(96)[0] > 200 && at(160)[1] > 200 && at(160)[0] < 60 && at(230)[1] > 200, "only a part of the {content} x {content} picture");
    }
}

/// A released feature's scaler stays until the GPU is past its last use, then it goes; so does one that is replaced by another size.
///   cargo test --release --lib released_scalers_on_the_gpu -- --ignored --nocapture
#[test]
#[ignore = "commits GPU work, counts all scalers of the process: run it alone"]
fn released_scalers_on_the_gpu() {
    let Some(fx) = Fx::new() else { return eprintln!("no Metal device") };
    let live = crate::upscale::live;
    let start = live();
    for n in 0..4u64 {
        let (mut c, _out) = fx.upscale(920 + n, 256);
        fx.submit(&[cmd(M4DX_OP_UPSCALE, c)]);
        // Another output size: a new scaler, the old one still held for the first submission.
        (c.output, c.out_w, c.out_h) = (fx.tex(384, 28, M4DX_TEXTURE_UNORDERED).1, 384, 384);
        fx.submit(&[cmd(M4DX_OP_UPSCALE, c)]);
        crate::upscale::release(920 + n);
        let held = live() - start;
        fx.wait();
        fx.submit(&[cmd(M4DX_OP_UPSCALE, c)]); // a late list: works, but leaves nothing behind
        fx.wait();
        fx.submit(&[fx.upload(c.motion, 256, &vec![0; 256 * 256 * 4])]); // the next submission lets go
        fx.wait();
        println!("feature {}: {held} held right after the release, {} left", 920 + n, live() - start);
        assert!((1..=2).contains(&held) && live() == start);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Cases {
    JoinRule,
    Carried,
    Scaler,
    ScalerOffline,
    Tail,
    Calls,
    Pass,
}

fn on_the_gpu(which: Cases) {
    let calls = which == Cases::Calls;
    let Some(device) = Device::create().map(Arc::new) else { return eprintln!("no Metal device") };
    let q = Arc::new(Queue::create(&device).expect("queue"));
    let lib = device.mtl.newLibraryWithSource_options_error(&objc2_foundation::NSString::from_str(SHADERS), None).expect("shaders");
    let f = |n: &str| lib.newFunctionWithName(&objc2_foundation::NSString::from_str(n)).expect("function");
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
    let render = |vs: &str, ps: &str, reads: bool| {
        let geo_writes = vs == "vs_over";
        let writes = geo_writes || ps == "ps_write" || ps == "ps_over";
        let d = MTLRenderPipelineDescriptor::new();
        d.setVertexFunction(Some(&f(vs)));
        d.setFragmentFunction(Some(&f(ps)));
        let depth = ps.starts_with("ps_depth");
        if depth {
            d.setDepthAttachmentPixelFormat(MTLPixelFormat::Depth32Float);
        } else {
            unsafe { d.colorAttachments().objectAtIndexedSubscript(0) }.setPixelFormat(MTLPixelFormat::RGBA8Unorm);
        }
        let ds = MTLDepthStencilDescriptor::new();
        ds.setDepthWriteEnabled(true);
        let ds = depth.then(|| Mtl(device.mtl.newDepthStencilStateWithDescriptor(&ds).expect("depth state")));
        into_handle(Object::Pipeline(Arc::new(crate::pipeline::Pipeline {
            device: device.clone(),
            state: crate::pso_defer::Lazy::ready(device.mtl.newRenderPipelineStateWithDescriptor_error(&d).expect("pipeline")),
            depth_stencil: [ds, None, None, None],
            cull: MTLCullMode::None,
            front_ccw: false,
            fill: MTLTriangleFillMode::Fill,
            depth_bias: (0.0, 0.0, 0.0),
            depth_clip: true,
            rootsig: None,
            needs_draw_params: false,
            vb_slots: 0,
            skip: false,
            rt_formats: [if depth { 0 } else { 28 }, 0, 0, 0, 0, 0, 0, 0],
            sample_count: 1,
            emu: None,
            so: None,
            depth_variants: None,
            strip_cut: 0,
            geo_reads: reads,
            writes_uavs: writes,
            geo_writes_uavs: geo_writes,
            geo_uav_access: geo_writes,
            uav_access: writes || ps == "ps_late",
            shader_hashes: [2, 2],
            rr_geo: crate::uavres::UavUse { access: true, any: true, ..Default::default() },
            rtc_ps: Default::default(),
        })))
    };
    let (slow, quick, over) = (kernel("slow"), kernel("quick"), kernel("over"));
    let (read, paint_slow, paint) = (render("vs_read", "ps", true), render("vs", "ps_slow", false), render("vs", "ps", false));
    let buf = |kind, size| Arc::new(Buffer::create(&device, size, kind).expect("buffer"));
    // X, readable by the CPU; two buffers nobody else uses; the target's pixels.
    let x = buf(M4DX_HEAP_READBACK, 8 * N as u64);
    let (xh, out) = (into_handle(Object::Buffer(x.clone())), buf(M4DX_HEAP_READBACK, (SIZE * SIZE * 4) as u64));
    let outh = into_handle(Object::Buffer(out.clone()));
    let other = [0; 2].map(|_| into_handle(Object::Buffer(buf(M4DX_HEAP_DEFAULT, 4096))));
    let rt = into_handle(Object::Texture(Arc::new(crate::device::Texture::create(&device, SIZE, SIZE, 28, 1, 1, 1).expect("texture"))));
    let va = x.gpu_va;

    let dispatch = |p: u64| {
        let mut s: m4dx_cmd_set_handle = zero();
        s.handle = p;
        let mut c: m4dx_cmd_dispatch = zero();
        (c.x, c.y, c.z) = (N / 64, 1, 1);
        [heap(va), cmd(M4DX_OP_SET_PIPELINE, s), cmd(M4DX_OP_DISPATCH, c)].concat()
    };
    let draw_to = |p: u64, rt: u64| {
        let mut t: m4dx_cmd_set_render_targets = zero();
        t.count = 1;
        t.rt[0] = m4dx_rt_view { texture: rt, format: 28, mip: 0, slice: 0, slices: 1 };
        // Without a scissor rect D3D12 draws nothing.
        let mut r: m4dx_cmd_set_scissors = zero();
        r.count = 1;
        r.rect[0] = m4dx_rect { left: 0, top: 0, right: SIZE as i32, bottom: SIZE as i32 };
        let mut s: m4dx_cmd_set_handle = zero();
        s.handle = p;
        let mut c: m4dx_cmd_draw = zero();
        (c.vertex_count, c.instance_count) = (3, 1);
        [heap(va), cmd(M4DX_OP_SET_RENDER_TARGETS, t), cmd(M4DX_OP_SET_SCISSORS, r), cmd(M4DX_OP_SET_PIPELINE, s), cmd(M4DX_OP_DRAW, c)].concat()
    };
    let draw = |p: u64| draw_to(p, rt);
    // Carried: X's last words name `depth_tex` instead of the colour texture in the cases that read it.
    let depth_tex = Arc::new(crate::device::Texture::create(&device, SIZE, SIZE, 40, M4DX_TEXTURE_DEPTH_STENCIL, 1, 1).expect("texture"));
    let depth_id: [u32; 2] = unsafe { std::mem::transmute(depth_tex.mtl.gpuResourceID()) };
    let depth = into_handle(Object::Texture(depth_tex));
    let draw_depth = |ps: &str| {
        let mut b = draw_to(render("vs", ps, false), 0);
        let mut t: m4dx_cmd_set_render_targets = zero();
        t.has_depth = 1;
        t.depth = m4dx_rt_view { texture: depth, format: 40, mip: 0, slice: 0, slices: 1 };
        let at = heap(va).len();
        let t = cmd(M4DX_OP_SET_RENDER_TARGETS, t);
        b[at..at + t.len()].copy_from_slice(&t);
        b
    };
    let clear = {
        let mut c: m4dx_cmd_clear_uav = zero();
        (c.buffer_va, c.buffer_size, c.values, c.comp) = (va, 4 * N as u64, [7; 4], M4DX_CLEAR_UINT);
        cmd(M4DX_OP_CLEAR_UAV, c)
    };
    let small = || copy(other[0], 0, other[1], 256);
    let uav = || barrier(0, 8, 8);
    let pixels = {
        let mut c: m4dx_cmd_copy_buffer_to_texture = zero();
        (c.src, c.dst, c.row_pitch, c.rows_per_image, c.w, c.hgt, c.d) = (outh, rt, SIZE * 4, SIZE, SIZE, SIZE, 1);
        cmd(M4DX_OP_COPY_TEXTURE_TO_BUFFER, c)
    };
    // Calls that found the queue still busy, and so got the barrier between calls.
    let busy = std::cell::Cell::new(0u32);
    // A list "" is the end of an ExecuteCommandLists call.
    let submit = |all: &[Vec<u8>]| {
        for lists in all.split(|l| l.is_empty()) {
            let lists: Vec<&[u8]> = lists.iter().map(|l| &l[..]).collect();
            let mut st = q.lock_now();
            device.commit_residency();
            let barrier = q.ecl_barrier_wanted(&st);
            busy.set(busy.get() + barrier as u32);
            let ecl = crate::discard::Ecl { scan: crate::discard::Scan::build(&lists), ..Default::default() };
            q.encode_chunk_here(&mut st, &lists, barrier, Some(SyncTail::default()), Some(ecl), true).expect("submit");
        }
        assert!(q.wait_idle(&q.lock_now()), "GPU timeout");
    };
    // The scaler's textures: SIZE to 2 * SIZE.
    let tex = |size, format, flags| Arc::new(crate::device::Texture::create(&device, size, size, format, flags, 1, 1).expect("texture"));
    let colour_tex = tex(SIZE, 28, M4DX_TEXTURE_RENDER_TARGET);
    let colour_id: [u32; 2] = unsafe { std::mem::transmute(colour_tex.mtl.gpuResourceID()) };
    let (colour, big) = (into_handle(Object::Texture(colour_tex)), tex(2 * SIZE, 28, M4DX_TEXTURE_UNORDERED));
    let big_id: [u32; 2] = unsafe { std::mem::transmute(big.mtl.gpuResourceID()) };
    let bigh = into_handle(Object::Texture(big.clone()));
    let scale = {
        let mut c: m4dx_cmd_upscale = zero();
        (c.feature, c.color, c.output) = (1, colour, bigh);
        c.depth = into_handle(Object::Texture(tex(SIZE, 40, M4DX_TEXTURE_DEPTH_STENCIL)));
        c.motion = into_handle(Object::Texture(tex(SIZE, 34, M4DX_TEXTURE_RENDER_TARGET)));
        (c.mv_scale_x, c.mv_scale_y, c.pre_exposure, c.flags) = (1.0, 1.0, 1.0, M4DX_UPSCALE_RESET);
        [barrier(colour, 4, 0x40), cmd(M4DX_OP_UPSCALE, c), barrier(colour, 0x40, 4)].concat()
    };
    #[derive(Clone, Copy, PartialEq)]
    enum See {
        /// The reader found the slow writer's values (or the clear's) everywhere.
        Behind,
        /// The target is red: the second pass's colour, or the vertex shader found the writer's values.
        Red,
    }
    let write = render("vs", "ps_write", false);
    let (to_read, call) = (barrier(xh, 8, 0x40), Vec::new());
    // (case, lists, what is right). The last ones are controls: the same without the copy.
    let cases: Vec<(&str, Vec<Vec<u8>>, See)> = if calls { vec![
        ("pixel shader writes X, X to NON_PIXEL | next call: vertex shader reads X", vec![[draw(write), to_read.clone()].concat(), call.clone(), draw(read)], See::Red),
        ("dispatch writes X, X to NON_PIXEL | next call: vertex shader reads X", vec![[dispatch(slow), to_read.clone()].concat(), call.clone(), draw(read)], See::Red),
        ("pixel shader writes X, X to PIXEL | next call: pixel shader reads X", vec![[draw(write), barrier(xh, 8, 0x80)].concat(), call.clone(), draw(render("vs", "ps_see", false))], See::Red),
        ("the same, the reader draws to another target", vec![[draw_to(write, colour), barrier(xh, 8, 0x80)].concat(), call.clone(), draw(render("vs", "ps_see", false))], See::Red),
        ("the same, X to PIXEL and NON_PIXEL", vec![[draw_to(write, colour), barrier(xh, 8, 0xc0)].concat(), call.clone(), draw(render("vs", "ps_see", false))], See::Red),
        ("control: no barrier at all, another target", vec![draw_to(write, colour), call.clone(), draw(render("vs", "ps_see", false))], See::Red),
        ("the same, X to PIXEL and NON_PIXEL, one call", vec![[draw_to(write, colour), barrier(xh, 8, 0xc0)].concat(), draw(render("vs", "ps_see", false))], See::Red),
        ("the same, X to PIXEL and NON_PIXEL, one list", vec![[draw_to(write, colour), barrier(xh, 8, 0xc0), draw(render("vs", "ps_see", false))].concat()], See::Red),
        ("dispatch writes X, X to PIXEL and NON_PIXEL | next call: pixel shader reads X", vec![[dispatch(slow), barrier(xh, 8, 0xc0)].concat(), call.clone(), draw(render("vs", "ps_see", false))], See::Red),
        ("draw to a target, target to PIXEL | next call: pixel shader reads it", vec![[draw_to(paint_slow, colour), barrier(colour, 4, 0x80)].concat(), call.clone(), draw(render("vs", "ps_tex", false))], See::Red),
        ("draw to a target, target to PIXEL and NON_PIXEL | next call: pixel shader reads it", vec![[draw_to(paint_slow, colour), barrier(colour, 4, 0xc0)].concat(), call.clone(), draw(render("vs", "ps_tex", false))], See::Red),
        ("the target, one call", vec![[draw_to(paint_slow, colour), barrier(colour, 4, 0xc0)].concat(), draw(render("vs", "ps_tex", false))], See::Red),
        ("draw to a target, target to PIXEL and NON_PIXEL at the start of the next call, pixel shader reads it", vec![draw_to(paint_slow, colour), call.clone(), [barrier(colour, 4, 0xc0), draw(render("vs", "ps_tex", false))].concat()], See::Red),
        ("the same in one call", vec![[draw(write), barrier(xh, 8, 0x80)].concat(), draw(render("vs", "ps_see", false))], See::Red),
        ("the first in one call", vec![[draw(write), to_read.clone()].concat(), draw(read)], See::Red),
    ] } else if which == Cases::Carried {
        let (see, tex) = (|| draw(render("vs", "ps_see", false)), || draw(render("vs", "ps_tex", false)));
        let two = |w: Vec<u8>, b: Vec<u8>, r: Vec<u8>| vec![[w, draw(paint)].concat(), [b, r].concat()];
        vec![
            ("target drawn before the pass, read in its second part", two(draw_to(paint_slow, colour), barrier(colour, 4, 0x80), tex()), See::Red),
            ("the same, transition before the first part", vec![[draw_to(paint_slow, colour), barrier(colour, 4, 0x80), draw(paint)].concat(), tex()], See::Red),
            ("depth drawn before the pass, read in its second part", two(draw_depth("ps_depth"), barrier(depth, 0x10, 0x80), draw(render("vs", "ps_see_depth", false))), See::Red),
            ("depth, to DEPTH_READ and PIXEL", two(draw_depth("ps_depth"), barrier(depth, 0x10, 0xa0), draw(render("vs", "ps_see_depth", false))), See::Red),
            ("X written by a pixel shader before the pass, read by a pixel shader in its second part", two(draw_to(write, colour), barrier(xh, 8, 0x80), see()), See::Red),
            ("X written by a dispatch, read by a pixel shader", two(dispatch(slow), barrier(xh, 8, 0x80), see()), See::Red),
            ("X written by a dispatch, read by a vertex shader", two(dispatch(slow), to_read.clone(), draw(read)), See::Red),
            ("control: the target without a transition", two(draw_to(paint_slow, colour), Vec::new(), tex()), See::Red),
            ("control: depth without a transition", two(draw_depth("ps_depth"), Vec::new(), draw(render("vs", "ps_see_depth", false))), See::Red),
            ("control: X without a transition", two(dispatch(slow), Vec::new(), see()), See::Red),
        ]
    } else if matches!(which, Cases::Scaler | Cases::ScalerOffline) {
        let x_then_scale = [draw(write), to_read.clone(), scale.clone()].concat();
        let scaled = [draw_to(paint_slow, colour), scale.clone()].concat();
        let (out_read, see) = (barrier(bigh, 8, 0x40), || draw(render("vs_scaled", "ps", true)));
        vec![
            ("pixel shader writes X, X to NON_PIXEL, scaler, vertex shader reads X", vec![[x_then_scale.clone(), draw(read)].concat()], See::Red),
            ("the same, vertex shader in the next list", vec![x_then_scale.clone(), draw(read)], See::Red),
            ("the same, vertex shader in the next call", vec![x_then_scale, call.clone(), draw(read)], See::Red),
            ("draw the colour, scaler, output to NON_PIXEL, vertex shader reads the output", vec![[scaled.clone(), out_read.clone(), see()].concat()], See::Red),
            ("the same, vertex shader in the next list", vec![[scaled.clone(), out_read.clone()].concat(), see()], See::Red),
            ("the same, transition and vertex shader in the next list", vec![scaled.clone(), [out_read.clone(), see()].concat()], See::Red),
            ("the same, UAV barrier, transition and vertex shader in the next list", vec![scaled.clone(), [uav(), out_read.clone(), see()].concat()], See::Red),
            ("the same, vertex shader in the next call", vec![[scaled, out_read].concat(), call.clone(), see()], See::Red),
        ]
    } else if which == Cases::Pass { vec![
        ("vertex shader reads X, X to COMMON, vertex shader writes X", vec![[draw(render("vs_late", "ps", true)), barrier(xh, 0x40, 0), draw(render("vs_over", "ps", true))].concat()], See::Red),
        ("vertex shader reads X, X to UAV, vertex shader writes X", vec![[draw(render("vs_late", "ps", true)), barrier(xh, 0x40, 8), draw(render("vs_over", "ps", true))].concat()], See::Red),
        (
            "pixel shader reads UAV X, Y from UAV to constant buffer, UAV barrier, pixel shader writes X",
            vec![[draw(render("vs", "ps_late", false)), barrier(other[0], 8, 1), uav(), draw(render("vs", "ps_over", false))].concat()],
            See::Red,
        ),
        ("pixel shader reads UAV X, UAV barrier, pixel shader writes X", vec![[draw(render("vs", "ps_late", false)), uav(), draw(render("vs", "ps_over", false))].concat()], See::Red),
        ("control: only the vertex reader", vec![draw(render("vs_late", "ps", true))], See::Red),
        ("control: only the pixel reader", vec![draw(render("vs", "ps_late", false))], See::Red),
    ] } else { vec![
        ("0 barrier: copy from X, X to UAV, a copy | write X", vec![[barrier(xh, 8, 0x800), copy(xh, 4 * N as u64, xh, 4 * N as u64), barrier(xh, 0x800, 8), small()].concat(), dispatch(over)], See::Behind),
        ("1 target: draw, a copy | draw", vec![[draw(paint_slow), small()].concat(), draw(paint)], See::Red),
        ("2 geometry: write X, X to NON_PIXEL, a copy | vertex shader reads X", vec![[dispatch(slow), barrier(xh, 8, 0x40), small()].concat(), draw(read)], See::Red),
        ("3 UAV: write X, a copy | UAV barrier, read X", vec![[dispatch(slow), small()].concat(), [uav(), dispatch(quick)].concat()], See::Behind),
        ("3b UAV: write X, a copy, UAV barrier | read X", vec![[dispatch(slow), small(), uav()].concat(), dispatch(quick)], See::Behind),
        ("3c UAV: clear X | UAV barrier, read X", vec![clear.clone(), [uav(), dispatch(quick)].concat()], See::Behind),
        ("control 1", vec![draw(paint_slow), draw(paint)], See::Red),
        ("control 2", vec![[dispatch(slow), barrier(xh, 8, 0x40)].concat(), draw(read)], See::Red),
        ("control 3", vec![dispatch(slow), [uav(), dispatch(quick)].concat()], See::Behind),
    ] };
    if which == Cases::ScalerOffline {
        ENCODE_ONLY.set(true);
        use sync_fuzz::trace::{self, Ev};
        trace::install(&device);
        let mut ctx = EncodeContext::create(&device).expect("encode context");
        for (name, lists, _) in &cases {
            for call in lists.split(|l| l.is_empty()) {
                let call: Vec<&[u8]> = call.iter().map(|l| &l[..]).collect();
                let ecl = crate::discard::Ecl { scan: crate::discard::Scan::build(&call), ..Default::default() };
                trace::start();
                let r = objc2::rc::autoreleasepool(|_| ctx.encode_lists(&call, (1, 1), Some(SyncTail::default()), Some(ecl), true));
                let events = trace::stop();
                assert!(r.is_ok(), "encode: {:?}", r.err());
                if std::env::var_os("FX_TRACE").is_some() {
                    println!("{name}\n{events:?}");
                }
                // The encoders of the scaler command: `pre`, MetalFX's, `post`. Its `pre` is the only one with that barrier.
                let Some(first) = events.iter().position(|e| matches!(e, Ev::Queue(a, b) if *a == MTLStages::All && *b == MTLStages::All)) else {
                    assert!(!call.iter().any(|l| l.windows(scale.len()).any(|w| w == &scale[..])), "{name}: no full barrier before the scaler");
                    continue;
                };
                let pos = events[..first].iter().rev().find_map(|e| if let Ev::Open(_, _, p) = e { Some(*p) } else { None });
                let opens: Vec<(usize, bool)> = events.iter().enumerate().filter_map(|(i, e)| if let Ev::Open(r, _, p) = e { (Some(*p) == pos).then_some((i, *r)) } else { None }).collect();
                assert!(opens.len() >= 3, "{name}: MetalFX opened no encoder");
                assert!(!opens[opens.len() - 2].1, "{name}: MetalFX's last encoder isn't a compute encoder: without M4DX_ECL_WIDE=1 later work may not wait for it");
                let post = opens.last().unwrap().0;
                let end = post + events[post..].iter().position(|e| matches!(e, Ev::End)).unwrap();
                assert!(events[post..end].iter().any(|e| matches!(e, Ev::Producer(a, b) if a.contains(Sync::COMPUTE) && *b == MTLStages::All)), "{name}: nothing waits for the scaler");
            }
        }
        return;
    }
    if which == Cases::JoinRule {
        let ei = {
            let mut b = draw(paint);
            b.truncate(b.len() - size_of::<m4dx_cmd_draw>());
            let mut c: m4dx_cmd_execute_indirect = zero();
            (c.args, c.stride, c.max_count, c.kind) = (other[0], 16, 1, M4DX_INDIRECT_DRAW);
            [b, cmd(M4DX_OP_EXECUTE_INDIRECT, c)].concat()
        };
        let stamp = {
            let mut c: m4dx_cmd_write_query = zero();
            (c.buffer, c.size, c.kind) = (xh, 8, M4DX_QUERY_TIMESTAMP);
            cmd(M4DX_OP_WRITE_QUERY, c)
        };
        let mut ctx = EncodeContext::create(&device).expect("encode context");
        let _on = Joined::auto();
        // A dispatch or copy that continues the call's barrier encoder (M4DX_ENC_FOLD) lies between two timestamps.
        for (name, first, want) in [("timestamp | timestamp", stamp.clone(), 1), ("timestamp, dispatch | timestamp", [stamp.clone(), dispatch(quick)].concat(), 0), ("timestamp, copy | timestamp", [stamp.clone(), small()].concat(), 0)] {
            let before = crate::timestamps::REUSES.get();
            let r = objc2::rc::autoreleasepool(|_| {
                let cb = device.mtl.newCommandBuffer().expect("command buffer");
                let alloc = device.mtl.newCommandAllocator().expect("allocator");
                cb.beginCommandBufferWithAllocator(&alloc);
                crate::timestamps::begin(&cb);
                ecl_open(&cb).expect("barrier encoder");
                let begin = || Err("no split expected");
                let mut sink = CollectSink { begin: &begin, window: (1, 1), out: Vec::new() };
                let mut tail = Some(SyncTail::default());
                let mut cur = cb;
                for l in [&first, &stamp] {
                    cur = ctx.enc.encode_stream_carry(&mut ctx.up, &mut sink, cur, l, None, Some(&mut tail), None, None)?;
                }
                crate::timestamps::end(&cur);
                Ok::<(), &'static str>(())
            });
            assert!(r.is_ok(), "{name}: {:?}", r.err());
            assert_eq!(crate::timestamps::REUSES.get() - before, want, "{name}: shared stamps");
        }
        for (name, lists, want) in [
            ("EI | EI", [ei.clone(), ei.clone()], 0),
            // No stamp before the pass, so the one in it couldn't get a value of its own: it ends the pass.
            ("EI, timestamp | EI", [[ei.clone(), stamp.clone()].concat(), ei.clone()], 0),
            ("EI | timestamp, EI", [ei.clone(), [stamp.clone(), ei.clone()].concat()], 0),
            ("timestamp, EI, timestamp | EI", [[stamp.clone(), ei.clone(), stamp.clone()].concat(), ei.clone()], 1),
            ("timestamp, EI | timestamp, EI", [[stamp.clone(), ei.clone()].concat(), [stamp.clone(), ei.clone()].concat()], 1),
            ("timestamp, EI | EI, timestamp", [[stamp.clone(), ei.clone()].concat(), [ei.clone(), stamp.clone()].concat()], 0),
            ("EI, timestamp, EI | EI", [[ei.clone(), stamp.clone(), ei.clone()].concat(), ei.clone()], 0),
        ] {
            let before = JOINS.get().0;
            let lists: Vec<&[u8]> = lists.iter().map(|l| &l[..]).collect();
            let ecl = crate::discard::Ecl { scan: crate::discard::Scan::build(&lists), ..Default::default() };
            let r = objc2::rc::autoreleasepool(|_| ctx.encode_lists(&lists, (1, 1), Some(SyncTail::default()), Some(ecl), true));
            assert!(r.is_ok(), "{name}: {:?}", r.err());
            assert_eq!(JOINS.get().0 - before, want, "{name}: joins");
        }
        return;
    }
    let runs: usize = std::env::var("TAIL_RUNS").ok().and_then(|v| v.parse().ok()).unwrap_or(100);
    let mut failed = Vec::new();
    for (i, (name, lists, see)) in cases.iter().enumerate() {
        let mut wrong = 0;
        for _ in 0..runs {
            let words = unsafe { std::slice::from_raw_parts_mut(x.cpu_ptr as *mut u32, 2 * N as usize) };
            words[..N as usize].fill(if i == 0 && which == Cases::Tail || which == Cases::Pass { 7 } else { 0 });
            words[N as usize..].fill(0);
            if which == Cases::Scaler {
                (words[2 * N as usize - 2], words[2 * N as usize - 1]) = (big_id[0], big_id[1]);
                submit(&[[draw_to(paint, colour), scale.clone()].concat()]);
            }
            if calls || which == Cases::Carried {
                let id = if name.contains("depth") { depth_id } else { colour_id };
                (words[2 * N as usize - 2], words[2 * N as usize - 1]) = (id[0], id[1]);
                let before = busy.get();
                submit(&[draw_to(paint, colour), draw_depth("ps_depth_old")]);
                busy.set(before);
            }
            let trace = which == Cases::Scaler && std::env::var_os("FX_TRACE").is_some();
            if trace {
                sync_fuzz::trace::install(&device);
                sync_fuzz::trace::start();
            }
            submit(lists);
            if trace {
                println!("{name}\n{:?}", sync_fuzz::trace::stop());
            }
            let ok = match see {
                See::Behind => words[N as usize..].iter().all(|v| v & 0xff == 7),
                See::Red => {
                    submit(std::slice::from_ref(&pixels));
                    let p = unsafe { std::slice::from_raw_parts(out.cpu_ptr as *const u32, (SIZE * SIZE) as usize) };
                    p.iter().all(|v| *v == 0xff00_00ff)
                }
            };
            wrong += !ok as usize;
        }
        println!("{wrong:4} of {runs} wrong: {name}{}", if calls { format!(" ({} call barriers)", busy.take()) } else { String::new() });
        // Carried's controls have no barrier: they should be wrong, or the case is too quick to show anything.
        if wrong > 0 && !(which == Cases::Carried && name.starts_with("control")) {
            failed.push(*name);
        }
    }
    assert!(failed.is_empty(), "M4DX_COPY_TAIL {}, M4DX_ECL_WIDE {}, M4DX_PASS_WAR {}, M4DX_INPASS_SPLIT {}: {failed:?}", copy_tail() as u8, ecl_wide() as u8, pass_war() as u8, inpass_split() as u8);
}

/// A chunk whose guessed start state was wrong is encoded again (`submit_chunks`). The scaler has a history of its own, which moves on with
/// every encode: it must be encoded once per call of the game, whatever happens to the chunk. Counted, not looked at.
#[test]
fn scaler_is_encoded_once_per_call() {
    const FEATURE: u64 = 77;
    let Some(device) = Device::create().map(Arc::new) else { return eprintln!("no Metal device") };
    let q = Queue::create(&device).expect("queue");
    let tex = |size, format, flags| into_handle(Object::Texture(Arc::new(crate::device::Texture::create(&device, size, size, format, flags, 1, 1).expect("texture"))));
    let buf = |size| into_handle(Object::Buffer(Arc::new(Buffer::create(&device, size, M4DX_HEAP_DEFAULT).expect("buffer"))));
    let (a, b) = (buf(4096), buf(4096));
    let mut c: m4dx_cmd_upscale = zero();
    c.feature = FEATURE as _;
    c.color = tex(256, 28, M4DX_TEXTURE_RENDER_TARGET);
    c.output = tex(512, 28, M4DX_TEXTURE_UNORDERED);
    c.depth = tex(256, 40, M4DX_TEXTURE_DEPTH_STENCIL);
    c.motion = tex(256, 34, M4DX_TEXTURE_RENDER_TARGET);
    (c.mv_scale_x, c.mv_scale_y, c.pre_exposure) = (1.0, 1.0, 1.0);
    let scale = [copy(b, 0, a, 256), cmd(M4DX_OP_UPSCALE, c)].concat();
    // Two calls of the same shape whose first lists end in different states: each call finds the other's as its guess.
    let ends = [copy(a, 0, b, 256), [copy(a, 0, b, 256), barrier(b, 0x400, 8), barrier(a, 0x400, 0x40)].concat()];
    let before = crate::upscale::encodes(FEATURE);
    for i in 0..8 {
        q.submit_chunks(&[&ends[i % 2], &scale], &[0, 1]).expect("submit");
    }
    assert!(q.wait_idle(&q.lock_now()), "GPU timeout");
    assert_eq!(crate::upscale::encodes(FEATURE) - before, 8);
}
