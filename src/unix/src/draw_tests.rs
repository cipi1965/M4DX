// SPDX-License-Identifier: LGPL-3.0-or-later
//! Draws on the GPU whose render area or scissor rects need care. They commit GPU work, so only on request:
//!   cargo test --release --lib draw_tests -- --ignored --nocapture
use super::*;
use crate::handles::{Object, into_handle};
use wire::*;

const SHADERS: &str = "
#include <metal_stdlib>
using namespace metal;
struct V { float4 p [[position]]; uint vp [[viewport_array_index]]; };
// Covers the viewport of its instance's number.
vertex V vs(uint i [[vertex_id]], uint n [[instance_id]]) { return { float4(i == 1 ? 3 : -1, i == 2 ? 3 : -1, 0, 1), n }; }
fragment float4 ps() { return float4(1, 0, 0, 1); }
";
const RED: u32 = 0xff00_00ff;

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

/// A pipeline handle around `state`, with one depth-stencil state for every kind of DSV.
fn pipeline(device: &Arc<Device>, d: &MTLRenderPipelineDescriptor, ds: Option<&ProtocolObject<dyn MTLDepthStencilState>>, rt: u32, emu: Option<crate::pipeline::Emu>) -> u64 {
    into_handle(Object::Pipeline(Arc::new(crate::pipeline::Pipeline {
        device: device.clone(),
        state: crate::pso_defer::Lazy::ready(device.mtl.newRenderPipelineStateWithDescriptor_error(d).expect("pipeline")),
        depth_stencil: std::array::from_fn(|_| ds.map(|s| crate::device::Mtl(s.retain()))),
        cull: MTLCullMode::None,
        front_ccw: false,
        fill: MTLTriangleFillMode::Fill,
        depth_bias: (0.0, 0.0, 0.0),
        depth_clip: true,
        rootsig: None,
        needs_draw_params: false,
        skip: false,
        rt_formats: [rt, 0, 0, 0, 0, 0, 0, 0],
        sample_count: 1,
        emu,
        so: None,
        depth_variants: None,
        strip_cut: 0,
        geo_reads: false,
        writes_uavs: false,
        geo_writes_uavs: false,
        geo_uav_access: false,
        uav_access: false,
        shader_hashes: [3, 3],
        vb_slots: 0,
        rr_geo: Default::default(),
        rtc_ps: Default::default(),
    })))
}

struct Rig {
    device: Arc<Device>,
    q: Arc<Queue>,
    pipeline: u64,
    out: Arc<Buffer>,
    out_handle: u64,
}

impl Rig {
    fn new() -> Option<Rig> {
        Rig::with(None)
    }

    fn with(emu: Option<crate::pipeline::Emu>) -> Option<Rig> {
        let device = Arc::new(Device::create()?);
        let q = Arc::new(Queue::create(&device).expect("queue"));
        let lib = device.mtl.newLibraryWithSource_options_error(&objc2_foundation::NSString::from_str(SHADERS), None).expect("shaders");
        let f = |n: &str| lib.newFunctionWithName(&objc2_foundation::NSString::from_str(n)).expect("function");
        let d = MTLRenderPipelineDescriptor::new();
        d.setVertexFunction(Some(&f("vs")));
        d.setFragmentFunction(Some(&f("ps")));
        // Needed for viewport_array_index.
        unsafe { d.setInputPrimitiveTopology(MTLPrimitiveTopologyClass::Triangle) };
        unsafe { d.colorAttachments().objectAtIndexedSubscript(0) }.setPixelFormat(MTLPixelFormat::RGBA8Unorm);
        let pipeline = pipeline(&device, &d, None, 28, emu);
        let out = Arc::new(Buffer::create(&device, 1 << 16, M4DX_HEAP_READBACK).expect("buffer"));
        let out_handle = into_handle(Object::Buffer(out.clone()));
        Some(Rig { device, q, pipeline, out, out_handle })
    }

    /// Clears nothing: a new texture is black (transparent). One draw of `instances` covering `views`; the mip's pixels.
    #[allow(clippy::too_many_arguments)]
    fn draw(&self, tex: u64, mip: u32, slice: u32, (w, h): (u32, u32), views: &[[f32; 4]], rects: &[[i32; 4]], instances: u32) -> Vec<u32> {
        let mut t: m4dx_cmd_set_render_targets = zero();
        t.count = 1;
        t.rt[0] = m4dx_rt_view { texture: tex, format: 28, mip, slice, slices: 1 };
        let mut v: m4dx_cmd_set_viewports = zero();
        v.count = views.len() as u32;
        for (d, s) in v.vp.iter_mut().zip(views) {
            *d = m4dx_viewport { x: s[0], y: s[1], w: s[2], h: s[3], min_depth: 0.0, max_depth: 1.0 };
        }
        let mut r: m4dx_cmd_set_scissors = zero();
        r.count = rects.len() as u32;
        for (d, s) in r.rect.iter_mut().zip(rects) {
            *d = m4dx_rect { left: s[0], top: s[1], right: s[2], bottom: s[3] };
        }
        let mut p: m4dx_cmd_set_handle = zero();
        p.handle = self.pipeline;
        let mut c: m4dx_cmd_draw = zero();
        (c.vertex_count, c.instance_count) = (3, instances);
        let mut topo: m4dx_cmd_set_u32 = zero();
        topo.value = 4;
        let mut b: m4dx_cmd_copy_buffer_to_texture = zero();
        (b.src, b.dst, b.row_pitch, b.rows_per_image, b.w, b.hgt, b.d, b.mip, b.slice) = (self.out_handle, tex, 256, h, w, h, 1, mip, slice);
        self.submit(&[
            [
                cmd(M4DX_OP_SET_RENDER_TARGETS, t),
                cmd(M4DX_OP_SET_VIEWPORTS, v),
                cmd(M4DX_OP_SET_SCISSORS, r),
                cmd(M4DX_OP_SET_TOPOLOGY, topo),
                cmd(M4DX_OP_SET_PIPELINE, p),
                cmd(M4DX_OP_DRAW, c),
            ]
            .concat(),
            cmd(M4DX_OP_COPY_TEXTURE_TO_BUFFER, b),
        ]);
        let all = unsafe { std::slice::from_raw_parts(self.out.cpu_ptr as *const u32, (64 * h) as usize) };
        all.chunks(64).flat_map(|row| &row[..w as usize]).copied().collect()
    }

    fn submit(&self, lists: &[Vec<u8>]) {
        for l in lists {
            {
                let mut st = self.q.lock_now();
                self.device.commit_residency();
                let barrier = self.q.ecl_barrier_wanted(&st);
                let ecl = crate::discard::Ecl { scan: crate::discard::Scan::build(&[&l[..]]), ..Default::default() };
                self.q.encode_chunk_here(&mut st, &[&l[..]], barrier, Some(SyncTail::default()), Some(ecl), true).expect("submit");
            }
            assert!(self.q.wait_idle(&self.q.lock_now()), "GPU timeout");
        }
    }
}

/// A draw into every mip of flat and tall textures fills it, also where one side is down to 1 pixel.
#[test]
#[ignore = "commits GPU work"]
fn small_mips() {
    let Some(rig) = Rig::new() else { return eprintln!("no Metal device") };
    let mut wrong = Vec::new();
    for (w, h, mips) in [(64u32, 16u32, 7u32), (16, 64, 7), (64, 1, 7), (32, 32, 6)] {
        let tex = into_handle(Object::Texture(Arc::new(crate::device::Texture::create(&rig.device, w, h, 28, 1, mips, 1).expect("texture"))));
        for mip in 0..mips {
            let (mw, mh) = ((w >> mip).max(1), (h >> mip).max(1));
            let p = rig.draw(tex, mip, 0, (mw, mh), &[[0.0, 0.0, mw as f32, mh as f32]], &[[0, 0, 4096, 4096]], 1);
            let red = p.iter().filter(|v| **v == RED).count();
            println!("{w}x{h} mip {mip} ({mw}x{mh}): {red} of {} pixels drawn", p.len());
            if red != p.len() {
                wrong.push((w, h, mip));
            }
        }
    }
    assert!(wrong.is_empty(), "not drawn: {wrong:?}");
}

/// Fewer or more scissor rects than viewports: a viewport without a rect of its own draws nothing (D3D12: rects that
/// RSSetScissorRects doesn't name are disabled), and Metal gets as many rects as viewports, as it asks for.
#[test]
#[ignore = "commits GPU work"]
fn scissor_counts() {
    let Some(rig) = Rig::new() else { return eprintln!("no Metal device") };
    let (left, right, all) = ([0.0, 0.0, 32.0, 64.0], [32.0, 0.0, 32.0, 64.0], [0, 0, 64, 64]);
    // (viewports, rects, instances: one per viewport drawn to, whether the left and right half get drawn)
    let cases: [(&str, &[[f32; 4]], &[[i32; 4]], u32, [bool; 2]); 4] = [
        ("2 viewports, 2 rects", &[left, right], &[all, all], 2, [true, true]),
        ("2 viewports, 1 rect", &[left, right], &[all], 2, [true, false]),
        ("1 viewport, 2 rects", &[left], &[all, all], 1, [true, false]),
        ("1 viewport, 2 rects, the first empty", &[left], &[[0; 4], all], 1, [false, false]),
    ];
    let mut wrong = Vec::new();
    for (name, views, rects, instances, want) in cases {
        let tex = into_handle(Object::Texture(Arc::new(crate::device::Texture::create(&rig.device, 64, 64, 28, 1, 1, 1).expect("texture"))));
        let p = rig.draw(tex, 0, 0, (64, 64), views, rects, instances);
        let half = |x: usize| p.chunks(64).flat_map(|row| &row[x..x + 32]).filter(|v| **v == RED).count();
        let got = [half(0), half(32)];
        println!("{name}: {} left, {} right of 2048 drawn", got[0], got[1]);
        if got != want.map(|w| w as usize * 2048) {
            wrong.push(name);
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// A depth view of any mip draws into that mip and no other (D3D12_TEX2D_DSV::MipSlice).
#[test]
#[ignore = "commits GPU work"]
fn depth_mips() {
    let Some(rig) = Rig::new() else { return eprintln!("no Metal device") };
    let lib = rig.device.mtl.newLibraryWithSource_options_error(&objc2_foundation::NSString::from_str(SHADERS), None).expect("shaders");
    let d = MTLRenderPipelineDescriptor::new();
    d.setVertexFunction(Some(&lib.newFunctionWithName(&objc2_foundation::NSString::from_str("vs")).expect("function")));
    unsafe { d.setInputPrimitiveTopology(MTLPrimitiveTopologyClass::Triangle) };
    d.setDepthAttachmentPixelFormat(MTLPixelFormat::Depth32Float);
    let ds = MTLDepthStencilDescriptor::new();
    ds.setDepthCompareFunction(MTLCompareFunction::Always);
    ds.setDepthWriteEnabled(true);
    let ds = rig.device.mtl.newDepthStencilStateWithDescriptor(&ds).expect("depth state");
    let mut p: m4dx_cmd_set_handle = zero();
    p.handle = pipeline(&rig.device, &d, Some(&ds), 0, None);
    let (size, mips) = (32u32, 6u32);
    let mut wrong = Vec::new();
    for mip in 0..mips {
        let tex = crate::device::Texture::create(&rig.device, size, size, 40, M4DX_TEXTURE_DEPTH_STENCIL, mips, 1).expect("texture");
        let tex = into_handle(Object::Texture(Arc::new(tex)));
        let clears = (0..mips).map(|m| {
            let mut c: m4dx_cmd_clear_dsv = zero();
            (c.texture, c.depth, c.flags, c.mip) = (tex, 1.0, 1, m);
            cmd(M4DX_OP_CLEAR_DSV, c)
        });
        let mut t: m4dx_cmd_set_render_targets = zero();
        t.has_depth = 1;
        t.depth = m4dx_rt_view { texture: tex, format: 40, mip, slice: 0, slices: 1 };
        let side = (size >> mip) as f32;
        let mut v: m4dx_cmd_set_viewports = zero();
        v.count = 1;
        v.vp[0] = m4dx_viewport { x: 0.0, y: 0.0, w: side, h: side, min_depth: 0.0, max_depth: 1.0 };
        let mut r: m4dx_cmd_set_scissors = zero();
        r.count = 1;
        r.rect[0] = m4dx_rect { left: 0, top: 0, right: 4096, bottom: 4096 };
        let mut topo: m4dx_cmd_set_u32 = zero();
        topo.value = 4;
        let mut c: m4dx_cmd_draw = zero();
        (c.vertex_count, c.instance_count) = (3, 1);
        rig.submit(&[
            clears.flatten().collect(),
            [
                cmd(M4DX_OP_SET_RENDER_TARGETS, t),
                cmd(M4DX_OP_SET_VIEWPORTS, v),
                cmd(M4DX_OP_SET_SCISSORS, r),
                cmd(M4DX_OP_SET_TOPOLOGY, topo),
                cmd(M4DX_OP_SET_PIPELINE, p),
                cmd(M4DX_OP_DRAW, c),
            ]
            .concat(),
        ]);
        for m in 0..mips {
            let s = size >> m;
            let mut b: m4dx_cmd_copy_buffer_to_texture = zero();
            (b.src, b.dst, b.row_pitch, b.rows_per_image, b.w, b.hgt, b.d, b.mip) = (rig.out_handle, tex, 256, s, s, s, 1, m);
            rig.submit(&[cmd(M4DX_OP_COPY_TEXTURE_TO_BUFFER, b)]);
            let all = unsafe { std::slice::from_raw_parts(rig.out.cpu_ptr as *const f32, (64 * s) as usize) };
            // The triangle lies at depth 0, the clears left 1.
            let drawn = all.chunks(64).flat_map(|row| &row[..s as usize]).filter(|z| **z == 0.0).count() as u32;
            println!("view of mip {mip}: {drawn} of {} texels of mip {m} drawn", s * s);
            if drawn != if m == mip { s * s } else { 0 } {
                wrong.push((mip, m, drawn));
            }
        }
    }
    assert!(wrong.is_empty(), "(view's mip, mip, texels drawn): {wrong:?}");
}

/// What a shader reads through an SRV of `format` from a 1x1 texture holding `texel`, in 8-bit steps: through the view
/// the PE side gets (view_create), and from the texture itself.
fn sampled(device: &Arc<Device>, format: u32, texel: &[u8]) -> [[u32; 4]; 2] {
    use objc2_foundation::NSString;
    let t = Arc::new(crate::device::Texture::create(device, 1, 1, format, M4DX_TEXTURE_CPU_ACCESS, 1, 1).expect("texture"));
    let region = MTLRegion { origin: MTLOrigin { x: 0, y: 0, z: 0 }, size: MTLSize { width: 1, height: 1, depth: 1 } };
    unsafe { t.mtl.replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, NonNull::new(texel.as_ptr() as *mut _).unwrap(), texel.len()) };
    let mut p: m4dx_view_create_params = zero();
    (p.texture, p.dxgi_format, p.mip_count, p.slice_count, p.view_type) = (into_handle(Object::Texture(t.clone())), format, 1, 1, M4DX_VIEW_2D);
    assert_eq!(unsafe { crate::view_create(&mut p as *mut _ as *mut _) }, 0, "view");
    let view = unsafe { crate::handles::view(p.view) };
    let src = "#include <metal_stdlib>
        using namespace metal;
        kernel void k(texture2d<float> a [[texture(0)]], texture2d<float> b [[texture(1)]], device uint4 *o [[buffer(0)]]) {
            constexpr sampler s(filter::nearest);
            o[0] = uint4(round(a.sample(s, 0.5, level(0)) * 255));
            o[1] = uint4(round(b.sample(s, 0.5, level(0)) * 255));
        }";
    let lib = device.mtl.newLibraryWithSource_options_error(&NSString::from_str(src), None).expect("shader");
    let k = device.mtl.newComputePipelineStateWithFunction_error(&lib.newFunctionWithName(&NSString::from_str("k")).unwrap()).expect("pipeline");
    let out = device.mtl.newBufferWithLength_options(32, MTLResourceOptions::StorageModeShared).expect("buffer");
    let cb = device.mtl.newCommandQueue().expect("queue").commandBuffer().expect("command buffer");
    let enc = cb.computeCommandEncoder().expect("encoder");
    enc.setComputePipelineState(&k);
    unsafe {
        enc.setTexture_atIndex(Some(view.as_ref().map_or(&*t.mtl, |v| &*v.mtl)), 0);
        enc.setTexture_atIndex(Some(&t.mtl), 1);
        enc.setBuffer_offset_atIndex(Some(&out), 0, 0);
    }
    let one = MTLSize { width: 1, height: 1, depth: 1 };
    enc.dispatchThreadgroups_threadsPerThreadgroup(one, one);
    enc.endEncoding();
    cb.commit();
    cb.waitUntilCompleted();
    assert_eq!(cb.status(), MTLCommandBufferStatus::Completed, "GPU error");
    unsafe { std::ptr::read(out.contents().as_ptr() as *const [[u32; 4]; 2]) }
}

/// DXGI's B4G4R4A4 is B, G, R, A from the low bits up.
#[test]
#[ignore = "commits GPU work"]
fn srv_b4g4r4a4() {
    let Some(device) = Device::create().map(Arc::new) else { return eprintln!("no Metal device") };
    let (r, g, b, a) = (3u16, 6, 9, 12);
    let [srv, raw] = sampled(&device, 115, &(a << 12 | r << 8 | g << 4 | b).to_le_bytes());
    println!("B4G4R4A4: SRV {srv:?}, Metal's ABGR4 {raw:?}");
    assert_eq!(srv, [r, g, b, a].map(|v| v as u32 * 17));
}

/// B8G8R8X8 has no alpha: an SRV reads 1, whatever the X byte holds.
#[test]
#[ignore = "commits GPU work"]
fn srv_b8g8r8x8() {
    let Some(device) = Device::create().map(Arc::new) else { return eprintln!("no Metal device") };
    for format in [88, 93] {
        let [srv, raw] = sampled(&device, format, &[0, 255, 0, 0]);
        println!("B8G8R8X8 ({format}): SRV {srv:?}, Metal's BGRA8 {raw:?}");
        assert_eq!(srv, [0, 255, 0, 255]);
    }
}

/// ExecuteIndirect whose signature sets root constants, with a geometry-shader pipeline: each command's draw gets its own
/// constants (they were all zero), the constant the signature doesn't name keeps its value, and a command past the
/// count buffer's count draws nothing. The topology is undefined, so no draw is encoded: only the arguments count here.
#[test]
#[ignore = "commits GPU work"]
fn emulated_indirect_root_constants() {
    let emu = crate::pipeline::Emu::Geometry(crate::gsemu::GeometryConfig { gs_vertex_size_in_bytes: 16, gs_max_input_primitives_per_mesh_threadgroup: 1, gs_instance_count: 1 });
    let Some(rig) = Rig::with(Some(emu)) else { return eprintln!("no Metal device") };
    let mut param: m4dx_root_param = zero();
    (param.type_, param.num_values) = (1, 3);
    let mut p: m4dx_rootsig_create_params = zero();
    (p.params, p.param_count) = (&param as *const _ as u64 as _, 1);
    let rs = into_handle(Object::RootSig(Arc::new(crate::pipeline::RootSig::create(&p).expect("root signature"))));
    // Records of two constants and a draw, 24 bytes; the count behind them.
    let records = [[11u32, 12, 3, 1, 0, 0], [21, 22, 3, 1, 0, 0], [31, 32, 3, 1, 0, 0]];
    unsafe {
        std::ptr::copy_nonoverlapping(records.as_ptr() as *const u8, rig.out.cpu_ptr as *mut u8, size_of_val(&records));
        std::ptr::write((rig.out.cpu_ptr + 256) as *mut u32, 2);
    }
    let mut sig: m4dx_cmd_root_handle = zero();
    sig.handle = rs;
    let mut k: m4dx_cmd_root_constants = zero();
    k.count = 3;
    k.values[..3].copy_from_slice(&[1, 2, 3]);
    let mut pso: m4dx_cmd_set_handle = zero();
    pso.handle = rig.pipeline;
    let mut topo: m4dx_cmd_set_u32 = zero();
    topo.value = 0;
    let mut t: m4dx_cmd_set_render_targets = zero();
    t.count = 1;
    let tex = into_handle(Object::Texture(Arc::new(crate::device::Texture::create(&rig.device, 64, 64, 28, 1, 1, 1).expect("texture"))));
    t.rt[0] = m4dx_rt_view { texture: tex, format: 28, mip: 0, slice: 0, slices: 1 };
    let mut c: m4dx_cmd_execute_indirect = zero();
    (c.args, c.kind, c.stride, c.max_count, c.draw_offset, c.npatch) = (rig.out_handle, M4DX_INDIRECT_DRAW, 24, 3, 8, 1);
    (c.count_buffer, c.count_offset) = (rig.out_handle, 256);
    // Constants 1 and 2 of parameter 0.
    c.patch[0] = m4dx_indirect_patch { root_index: 0, dest_word: 1, words: 2, src_offset: 0 };
    tests::EMU_ROOTS.lock().unwrap().clear();
    rig.submit(&[[
        cmd(M4DX_OP_SET_RENDER_TARGETS, t),
        cmd(M4DX_OP_SET_TOPOLOGY, topo),
        cmd(M4DX_OP_SET_PIPELINE, pso),
        cmd(M4DX_OP_SET_ROOT_SIGNATURE, sig),
        cmd(M4DX_OP_SET_ROOT_CONSTANTS, k),
        cmd(M4DX_OP_EXECUTE_INDIRECT, c),
    ]
    .concat()]);
    let got: Vec<Vec<u32>> = tests::EMU_ROOTS.lock().unwrap().iter().map(|d| d.chunks(4).take(3).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect()).collect();
    assert_eq!(got, [[1, 11, 12], [1, 21, 22], [1, 2, 3]]);
}
