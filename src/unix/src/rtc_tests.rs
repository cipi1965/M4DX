// SPDX-License-Identifier: LGPL-3.0-or-later
//! M4DX_RT_COMPRESS (rtc.rs) on the GPU: a draw samples the texture that is bound as its render target.
//! T holds a known pattern. The draw reads T at the mirrored position and compares, so a wrong read shows as a pixel
//! that isn't red in the second target. The draw doesn't write T (write mask 0: T may be in a read state, the only way a
//! correct D3D12 app could get here), or writes back what is there, or writes other values (T in RENDER_TARGET: D3D12
//! doesn't allow the read; HZD does it). The last is the control: it shows what compression does to such a read.
//! M4DX_RT_COMPRESS_SELF=1: the control and more cases must be right as well: every read finds what T held before the
//! pass, and T holds what was drawn afterwards, for later draws, lists and calls.
//!   [M4DX_RT_COMPRESS_SELF=1] cargo test --release --lib rtc_self_read_on_the_gpu -- --ignored --nocapture
//!   RTC_RUNS=<n> runs per case (default 50)
use super::*;
use crate::handles::{Object, into_handle};
use wire::*;

const SHADERS: &str = "
#include <metal_stdlib>
using namespace metal;
struct V { float4 p [[position]]; };
struct Tex { texture2d<float> t; };
struct Out { float4 t [[color(0)]]; float4 see [[color(1)]]; };
vertex V vs(uint i [[vertex_id]]) { return { float4(i == 1 ? 3 : -1, i == 2 ? 3 : -1, 0, 1) }; }
static uint spin(uint v, uint n) { for (uint i = 0; i < n; i++) v = v * 1664525 + 1013904223; return v; }
// Some 64x64 blocks flat, some smooth, some noise; every value is exact in half precision.
static float4 pattern(uint2 p, uint k = 0) {
    uint kind = (p.x / 64 + p.y / 64 + k) % 3, n = spin(p.y * 1024 + p.x, 3) >> 3;
    uint4 v = kind == 0 ? uint4(200, 40, 90, 255) : kind == 1 ? uint4(p.x / 4, p.y / 4, (p.x + p.y) / 8, 255) : uint4(n, n >> 8, n >> 16, n >> 21);
    return float4(v & 255) / 256;
}
fragment float4 ps_fill(V v [[stage_in]]) { return pattern(uint2(v.p.xy)); }
fragment float4 ps_fill2(V v [[stage_in]]) { return pattern(uint2(v.p.xy), 2); }
static bool good(uint2 p, device const Tex &x) { return all(x.t.read(p) == pattern(p)); }
// Some tiles take long, so that tiles are stored while others still read.
fragment Out ps_mirror(V v [[stage_in]], device const Tex &x [[buffer(0)]]) {
    uint2 p = uint2(v.p.xy), t = p / 32;
    uint n = spin(p.x, (t.x * 7 + t.y * 13) % 8 == 0 ? 5000 : 1);
    return { pattern(p), float4(good(1023 - p, x), 0, n == 1 ? 1 : 0, 1) };
}
// The same, but T gets other values: a read may find the old ones or the new ones, nothing else.
fragment Out ps_change(V v [[stage_in]], device const Tex &x [[buffer(0)]]) {
    uint2 p = uint2(v.p.xy), t = p / 32, m = 1023 - p;
    uint n = spin(p.x, (t.x * 7 + t.y * 13) % 8 == 0 ? 5000 : 1);
    float4 c = x.t.read(m);
    return { pattern(p, 1), float4(all(c == pattern(m)) || all(c == pattern(m, 1)), all(c == pattern(m)), n == 1 ? 1 : 0, 1) };
}
// After a clear of T to 0.5: the reads find the clear.
fragment Out ps_cleared(V v [[stage_in]], device const Tex &x [[buffer(0)]]) {
    uint2 p = uint2(v.p.xy);
    bool old = all(x.t.read(1023 - p) == 0.5);
    return { pattern(p, 1), float4(old, old, 0, 1) };
}
// Slice 1 of an array is read and written; slice 0 keeps pattern 2.
struct TexA { texture2d_array<float> t; };
fragment Out ps_slice(V v [[stage_in]], device const TexA &x [[buffer(0)]]) {
    uint2 p = uint2(v.p.xy), m = 1023 - p;
    bool old = all(x.t.read(m, 1) == pattern(m));
    return { pattern(p, 1), float4(old, old, 0, 1) };
}
fragment float4 ps_slices(V v [[stage_in]], device const TexA &x [[buffer(0)]]) {
    uint2 p = uint2(v.p.xy);
    bool good = all(x.t.read(p, 0) == pattern(p, 2)) && all(x.t.read(p, 1) == pattern(p, 1));
    return float4(good, good, 0, 1);
}
fragment float4 ps_changed(V v [[stage_in]], device const Tex &x [[buffer(0)]]) {
    uint2 p = uint2(v.p.xy);
    bool good = all(x.t.read(p) == pattern(p, 1));
    return float4(good, good, 0, 1);
}
fragment float4 ps_check(V v [[stage_in]], device const Tex &x [[buffer(0)]]) { return float4(good(uint2(v.p.xy), x), 0, 0, 1); }
// Two targets, read in turn; any whole old or new value is right.
struct Two { texture2d<float> a, b; };
struct Out2 { float4 a [[color(0)]]; float4 b [[color(1)]]; float4 see [[color(2)]]; };
static Out2 two(uint2 p, texture2d<float> t) {
    uint2 m = 1023 - p;
    float4 c = t.read(m);
    bool ok = all(c == pattern(m)) || all(c == pattern(m, 1));
    return { pattern(p, 1), pattern(p, 1), float4(ok, ok, 0, 1) };
}
fragment Out2 ps_two_a(V v [[stage_in]], device const Two &x [[buffer(0)]]) { return two(uint2(v.p.xy), x.a); }
fragment Out2 ps_two_b(V v [[stage_in]], device const Two &x [[buffer(0)]]) { return two(uint2(v.p.xy), x.b); }
fragment float4 ps_two(V v [[stage_in]], device const Two &x [[buffer(0)]]) {
    uint2 p = uint2(v.p.xy);
    bool good = all(x.a.read(p) == pattern(p, 1)) && all(x.b.read(p) == pattern(p, 1));
    return float4(good, good, 0, 1);
}
";
const SIZE: u32 = 1024;
const T_FORMAT: u32 = 10; // RGBA16_FLOAT

/// Passes that drew into a twin (Encoder::redirect), on any thread.
pub static TWIN_PASSES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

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

#[test]
#[ignore = "commits GPU work"]
fn rtc_self_read_on_the_gpu() {
    let Some(device) = Device::create().map(Arc::new) else { return eprintln!("no Metal device") };
    let q = Arc::new(Queue::create(&device).expect("queue"));
    let lib = device.mtl.newLibraryWithSource_options_error(&objc2_foundation::NSString::from_str(SHADERS), None).expect("shaders");
    let f = |n: &str| lib.newFunctionWithName(&objc2_foundation::NSString::from_str(n)).expect("function");
    let read_id = std::cell::Cell::new(0u64);
    let render = |ps: &str, formats: &[u32], mask0: bool| {
        let d = MTLRenderPipelineDescriptor::new();
        d.setVertexFunction(Some(&f("vs")));
        d.setFragmentFunction(Some(&f(ps)));
        let mut rt_formats = [0; 8];
        for (i, &x) in formats.iter().enumerate() {
            let a = unsafe { d.colorAttachments().objectAtIndexedSubscript(i) };
            a.setPixelFormat(crate::formats::texture_format(x, false).expect("format"));
            if i == 0 && mask0 {
                a.setWriteMask(MTLColorWriteMask::None);
            }
            rt_formats[i] = x;
        }
        into_handle(Object::Pipeline(Arc::new(crate::pipeline::Pipeline {
            device: device.clone(),
            state: crate::pso_defer::Lazy::ready(device.mtl.newRenderPipelineStateWithDescriptor_error(&d).expect("pipeline")),
            depth_stencil: [None, None, None, None],
            cull: MTLCullMode::None,
            front_ccw: false,
            fill: MTLTriangleFillMode::Fill,
            depth_bias: (0.0, 0.0, 0.0),
            depth_clip: true,
            rootsig: None,
            needs_draw_params: false,
            vb_slots: 0,
            skip: false,
            rt_formats,
            sample_count: 1,
            emu: None,
            so: None,
            depth_variants: None,
            strip_cut: 0,
            geo_reads: false,
            writes_uavs: false,
            geo_writes_uavs: false,
            geo_uav_access: false,
            uav_access: false,
            shader_hashes: [2, 2],
            rr_geo: Default::default(),
            rtc_ps: if ps.starts_with("ps_fill") { Default::default() } else { crate::uavres::UavUse { access: true, test_keys: Some(vec![read_id.get()]), ..Default::default() } },
        })))
    };
    let buf = |size| Arc::new(Buffer::create(&device, size, M4DX_HEAP_READBACK).expect("buffer"));
    let (ids, out) = (buf(256), buf((SIZE * SIZE * 4) as u64));
    let outh = into_handle(Object::Buffer(out.clone()));
    let target = || into_handle(Object::Texture(Arc::new(crate::device::Texture::create(&device, SIZE, SIZE, 28, M4DX_TEXTURE_RENDER_TARGET, 1, 1).expect("texture"))));
    // What the reads of the draw found, and what a later draw found in T.
    let (see, later) = (target(), target());
    // A list "" is the end of an ExecuteCommandLists call; the CPU waits only at the end.
    let submit = |all: &[Vec<u8>]| {
        for lists in all.split(|l| l.is_empty()) {
            let lists: Vec<&[u8]> = lists.iter().map(|l| &l[..]).collect();
            device.commit_residency();
            // Carried passes and barrier states between the lists as in the game: Queue::submit_lists.
            let lists: Vec<m4dx_cmd_list> = lists.iter().map(|l| m4dx_cmd_list { data: l.as_ptr() as u64, size: l.len() as u64, enc: 0 }).collect();
            q.submit_lists(&lists, true).expect("submit");
        }
        assert!(q.wait_idle(&q.lock_now()), "GPU timeout");
    };
    let slice = std::cell::Cell::new(0u32);
    let draw = |p: u64, rts: &[(u64, u32)]| {
        let mut h: m4dx_cmd_descriptor_heaps = zero();
        h.resource_heap_va = ids.gpu_va;
        let mut t: m4dx_cmd_set_render_targets = zero();
        t.count = rts.len() as _;
        for (i, &(texture, format)) in rts.iter().enumerate() {
            t.rt[i] = m4dx_rt_view { texture, format, mip: 0, slice: slice.get(), slices: 1 };
        }
        let mut r: m4dx_cmd_set_scissors = zero();
        r.count = 1;
        r.rect[0] = m4dx_rect { left: 0, top: 0, right: SIZE as i32, bottom: SIZE as i32 };
        let mut s: m4dx_cmd_set_handle = zero();
        s.handle = p;
        let mut c: m4dx_cmd_draw = zero();
        (c.vertex_count, c.instance_count) = (3, 1);
        [cmd(M4DX_OP_SET_DESCRIPTOR_HEAPS, h), cmd(M4DX_OP_SET_RENDER_TARGETS, t), cmd(M4DX_OP_SET_SCISSORS, r), cmd(M4DX_OP_SET_PIPELINE, s), cmd(M4DX_OP_DRAW, c)].concat()
    };
    let barrier = |texture, before, after| {
        let mut c: m4dx_cmd_barrier = zero();
        (c.texture, c.state_before, c.state_after) = (texture, before, after);
        cmd(M4DX_OP_BARRIER, c)
    };
    // Pixels of `t` with a channel of `mask` that isn't full.
    let wrong = |t: u64, mask: u32| {
        let mut c: m4dx_cmd_copy_buffer_to_texture = zero();
        (c.src, c.dst, c.row_pitch, c.rows_per_image, c.w, c.hgt, c.d) = (outh, t, SIZE * 4, SIZE, SIZE, SIZE, 1);
        submit(&[cmd(M4DX_OP_COPY_TEXTURE_TO_BUFFER, c)]);
        let p = unsafe { std::slice::from_raw_parts(out.cpu_ptr as *const u32, (SIZE * SIZE) as usize) };
        p.iter().filter(|v| **v & mask != mask).count()
    };
    let clear = |t: u64, format: u32, v: f32| {
        let mut c: m4dx_cmd_clear_rtv = zero();
        (c.texture, c.dxgi_format, c.rgba) = (t, format, [v; 4]);
        cmd(M4DX_OP_CLEAR_RTV, c)
    };
    let runs: usize = std::env::var("RTC_RUNS").ok().and_then(|v| v.parse().ok()).unwrap_or(50);
    let own = crate::rtc::self_on();
    let mut failed = Vec::new();
    for (compressed, layers) in [(false, 1), (true, 1), (true, 2)] {
        crate::rtc::FORCE.store(if compressed { 2 } else { 1 }, std::sync::atomic::Ordering::Relaxed);
        let tex = Arc::new(crate::device::Texture::create(&device, SIZE, SIZE, T_FORMAT, M4DX_TEXTURE_RENDER_TARGET | M4DX_TEXTURE_UNORDERED, 1, layers).expect("texture"));
        if tex.rtc.as_ref().is_none_or(|r| r.compressed != compressed) {
            return eprintln!("this GPU doesn't compress render targets only without ShaderWrite: nothing to test");
        }
        let id = tex.mtl.gpuResourceID().to_raw();
        unsafe { *(ids.cpu_ptr as *mut u64) = id };
        read_id.set(id);
        let t = into_handle(Object::Texture(tex.clone()));
        crate::rtc::note_view(id, t, 0, 1, 0, layers);
        let (one, two) = ([(t, T_FORMAT)], [(t, T_FORMAT), (see, 28)]);
        let fill = render("ps_fill", &[T_FORMAT], false);
        let (to_read, back, call) = (barrier(t, 4, 0xc0), barrier(t, 0xc0, 4), Vec::new());
        let start = [clear(see, 28, 0.0), clear(later, 28, 0.0)].concat();
        // (case, lists, how `see` must be, whether it must be right without M4DX_RT_COMPRESS_SELF)
        let mut cases: Vec<(&str, Vec<Vec<u8>>, u32, bool)> = Vec::new();
        if layers == 1 {
            let (unwritten, rewrite) = (render("ps_mirror", &[T_FORMAT, 28], true), render("ps_mirror", &[T_FORMAT, 28], false));
            let (change, cleared) = (render("ps_change", &[T_FORMAT, 28], false), render("ps_cleared", &[T_FORMAT, 28], false));
            let (same, changed) = (draw(render("ps_check", &[28], false), &[(later, 28)]), draw(render("ps_changed", &[28], false), &[(later, 28)]));
            // Both filled and read in the same way: only the draw between them differs.
            let begin = [start.clone(), draw(fill, &one)].concat();
            cases.push(("bound, write mask 0, T in PIXEL_SHADER_RESOURCE (perhaps legal)", vec![[begin.clone(), barrier(t, 4, 0x80), draw(unwritten, &two), same.clone(), barrier(t, 0x80, 4)].concat()], 0xff, true));
            cases.push(("writes back the same values, T in RENDER_TARGET (illegal)", vec![[begin.clone(), draw(rewrite, &two), to_read.clone(), same, back.clone()].concat()], 0xff, true));
            let tail = [to_read.clone(), changed.clone(), back.clone()].concat();
            let both = if own { 0xffff } else { 0xff };
            cases.push(("control, writes other values, T in RENDER_TARGET (illegal)", vec![[begin.clone(), draw(change, &two), tail.clone()].concat()], both, false));
            if own {
                cases.push(("the same, T read in the next list", vec![[begin.clone(), draw(change, &two)].concat(), tail.clone()], both, false));
                cases.push(("the same, the transition in the first list", vec![[begin.clone(), draw(change, &two), to_read.clone()].concat(), [changed.clone(), back.clone()].concat()], both, false));
                cases.push(("the same, T read in the next call", vec![[begin.clone(), draw(change, &two)].concat(), call, tail.clone()], both, false));
                cases.push(("filled in the same pass", vec![[start.clone(), draw(fill, &two), draw(change, &two), tail.clone()].concat()], both, false));
                cases.push(("filled in the list before, the pass still open", vec![[start.clone(), draw(fill, &two)].concat(), [draw(change, &two), tail.clone()].concat()], both, false));
                cases.push(("after a clear", vec![[start.clone(), clear(t, T_FORMAT, 0.5), draw(cleared, &two), tail].concat()], both, false));
            }
        } else if own {
            let fill2 = render("ps_fill2", &[T_FORMAT], false);
            let first = [start, draw(fill2, &one)].concat();
            slice.set(1);
            let mut middle = draw(fill, &one);
            // Two targets with different slices.
            let mut rts: m4dx_cmd_set_render_targets = zero();
            rts.count = 2;
            rts.rt[0] = m4dx_rt_view { texture: t, format: T_FORMAT, mip: 0, slice: 1, slices: 1 };
            rts.rt[1] = m4dx_rt_view { texture: see, format: 28, mip: 0, slice: 0, slices: 1 };
            let mut s: m4dx_cmd_set_handle = zero();
            s.handle = render("ps_slice", &[T_FORMAT, 28], false);
            let mut d: m4dx_cmd_draw = zero();
            (d.vertex_count, d.instance_count) = (3, 1);
            middle.extend([cmd(M4DX_OP_SET_RENDER_TARGETS, rts), cmd(M4DX_OP_SET_PIPELINE, s), cmd(M4DX_OP_DRAW, d)].concat());
            slice.set(0);
            let end = draw(render("ps_slices", &[28], false), &[(later, 28)]);
            cases.push(("one slice of an array", vec![[first, middle, to_read, end, back].concat()], 0xffff, false));
        }
        for (name, lists, mask, always) in cases {
            let (mut bad, mut worst, mut after) = (0, 0, 0);
            for _ in 0..runs {
                submit(&lists);
                let n = wrong(see, mask);
                bad += (n > 0) as usize;
                worst = worst.max(n);
                after = after.max(wrong(later, 0xff));
            }
            println!("{}: {name}: {bad} of {runs} runs wrong, worst {worst} pixels; T afterwards: {after} wrong", if compressed { "compressed " } else { "ShaderWrite" });
            // With ShaderWrite a read may find the new values: only garbage counts, which the control's red channel shows.
            if (bad > 0 || after > 0) && (always || own && compressed) {
                failed.push(name);
            }
        }
        assert_eq!(compressed && own, tex.rtc.as_ref().unwrap().twin_if_created().is_some(), "a compressed target has its twin from the start");
    }
    if own {
        crate::rtc::FORCE.store(2, std::sync::atomic::Ordering::Relaxed);
        let a = Arc::new(crate::device::Texture::create(&device, SIZE, SIZE, T_FORMAT, M4DX_TEXTURE_RENDER_TARGET | M4DX_TEXTURE_UNORDERED, 1, 1).expect("texture"));
        crate::rtc::FORCE.store(2, std::sync::atomic::Ordering::Relaxed);
        let b = Arc::new(crate::device::Texture::create(&device, SIZE, SIZE, T_FORMAT, M4DX_TEXTURE_RENDER_TARGET | M4DX_TEXTURE_UNORDERED, 1, 1).expect("texture"));
        let id = [a.mtl.gpuResourceID().to_raw(), b.mtl.gpuResourceID().to_raw()];
        unsafe { *(ids.cpu_ptr as *mut [u64; 2]) = id };
        let (a, b) = (into_handle(Object::Texture(a)), into_handle(Object::Texture(b)));
        crate::rtc::note_view(id[0], a, 0, 1, 0, 1);
        crate::rtc::note_view(id[1], b, 0, 1, 0, 1);
        let formats = [T_FORMAT, T_FORMAT, 28];
        read_id.set(id[0]);
        let reads_a = render("ps_two_a", &formats, false);
        read_id.set(id[1]);
        let reads_b = render("ps_two_b", &formats, false);
        let (fill, check) = (render("ps_fill", &[T_FORMAT], false), render("ps_two", &[28], false));
        let mut list = [clear(see, 28, 0.0), clear(later, 28, 0.0), draw(fill, &[(a, T_FORMAT)]), draw(fill, &[(b, T_FORMAT)])].concat();
        list.extend(draw(reads_a, &[(a, T_FORMAT), (b, T_FORMAT), (see, 28)]));
        // Eight bands of the picture, drawn by the two pipelines in turn.
        let from = list.len();
        for i in 0..8 {
            let mut r: m4dx_cmd_set_scissors = zero();
            r.count = 1;
            r.rect[0] = m4dx_rect { left: 0, top: i * 128, right: SIZE as i32, bottom: (i + 1) * 128 };
            let mut s: m4dx_cmd_set_handle = zero();
            s.handle = if i % 2 == 0 { reads_a } else { reads_b };
            let mut c: m4dx_cmd_draw = zero();
            (c.vertex_count, c.instance_count) = (3, 1);
            list.extend([cmd(M4DX_OP_SET_SCISSORS, r), cmd(M4DX_OP_SET_PIPELINE, s), cmd(M4DX_OP_DRAW, c)].concat());
        }
        assert!(list.len() > from);
        list.extend([barrier(a, 4, 0xc0), barrier(b, 4, 0xc0), draw(check, &[(later, 28)]), barrier(a, 0xc0, 4), barrier(b, 0xc0, 4)].concat());
        let mut bad = 0;
        for _ in 0..runs {
            TWIN_PASSES.store(0, std::sync::atomic::Ordering::Relaxed);
            submit(&[list.clone()]);
            // One pass for the first target alone, one from the first draw that reads the other.
            assert_eq!(TWIN_PASSES.load(std::sync::atomic::Ordering::Relaxed), 2, "passes for nine draws that read two targets in turn");
            bad += (wrong(see, 0xffff) + wrong(later, 0xffff) > 0) as usize;
        }
        println!("compressed : two targets read in turn: {bad} of {runs} runs wrong");
        if bad > 0 {
            failed.push("two targets read in turn");
        }
        // A target no draw was seen reading, past the draws that are all checked: the read is found within 17 frames (Rtc::watch),
        // and from then on every such draw goes to the twin.
        crate::rtc::FORCE.store(2, std::sync::atomic::Ordering::Relaxed);
        let late = Arc::new(crate::device::Texture::create(&device, SIZE, SIZE, T_FORMAT, M4DX_TEXTURE_RENDER_TARGET | M4DX_TEXTURE_UNORDERED, 1, 1).expect("texture"));
        let id = late.mtl.gpuResourceID().to_raw();
        unsafe { *(ids.cpu_ptr as *mut u64) = id };
        read_id.set(id);
        let r = late.rtc.as_deref().unwrap();
        for _ in 0..5000 {
            r.watch();
        }
        assert!(!r.is_marked());
        let t = into_handle(Object::Texture(late.clone()));
        crate::rtc::note_view(id, t, 0, 1, 0, 1);
        let list = [draw(render("ps_fill", &[T_FORMAT], false), &[(t, T_FORMAT)]), draw(render("ps_change", &[T_FORMAT, 28], false), &[(t, T_FORMAT), (see, 28)])].concat();
        let seen: Vec<bool> = (0..60)
            .map(|_| {
                TWIN_PASSES.store(0, std::sync::atomic::Ordering::Relaxed);
                submit(&[list.clone()]);
                crate::rtc::present();
                TWIN_PASSES.load(std::sync::atomic::Ordering::Relaxed) > 0
            })
            .collect();
        let first = seen.iter().position(|s| *s);
        println!("compressed : a read that begins late: found in frame {first:?}");
        if first.is_none_or(|f| f > 17 || !seen[f..].iter().all(|s| *s)) || !late.rtc.as_deref().unwrap().is_marked() {
            failed.push("a read that begins late");
        }
    }
    assert!(failed.is_empty(), "M4DX_RT_COMPRESS_SELF {}: {failed:?}", own as u8);
}

/// No memory for the second texture: the target isn't compressed (no GPU work).
#[test]
fn rtc_without_memory_for_the_twin() {
    let Some(device) = Device::create().map(Arc::new) else { return eprintln!("no Metal device") };
    let shape = crate::device::TexShape::simple_2d(256, 256, T_FORMAT, M4DX_TEXTURE_RENDER_TARGET | M4DX_TEXTURE_UNORDERED);
    let decide = || {
        crate::rtc::FORCE.store(2, std::sync::atomic::Ordering::Relaxed);
        crate::rtc::decide(&device.mtl, &shape)
    };
    let Some(mut r) = decide().filter(|r| r.compressed) else { return eprintln!("this GPU doesn't compress render targets only without ShaderWrite: nothing to test") };
    r.twin_or_uncompressed(&device);
    assert!(r.compressed && r.twin_if_created().is_some());
    device.remove_resident(ProtocolObject::from_ref(r.twin_if_created().unwrap()));
    crate::rtc::NO_MEMORY.set(true);
    let mut r = decide().unwrap();
    r.twin_or_uncompressed(&device);
    assert!(!r.compressed && r.twin_if_created().is_none() && r.twin(&device).is_none());
    if crate::rtc::self_on() {
        crate::rtc::FORCE.store(2, std::sync::atomic::Ordering::Relaxed);
        let t = crate::device::Texture::create_shaped(&device, &shape, None).expect("texture");
        assert!(t.mtl.usage().contains(MTLTextureUsage::ShaderWrite) && !t.rtc.as_ref().unwrap().compressed);
    }
    crate::rtc::NO_MEMORY.set(false);
}
