// SPDX-License-Identifier: LGPL-3.0-or-later
//! Built-in compute kernels for ClearUnorderedAccessView{Uint,Float} (and D24 depth conversion for copies).
//!
//! Textures are reached by `gpuResourceID` through a small argument buffer (no extra view objects);
//! one kernel per (component type, texture type).
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::*;

use crate::device::{Device, Mtl};
use crate::wire;

const TYPES: [(&str, &str); 3] = [("f", "float"), ("u", "uint"), ("i", "int")];
/// (suffix, MSL texture type, coordinate expression, grid dimension)
const DIMS: [(&str, &str, &str); 5] = [
    ("1d", "texture1d", "gid.x + a.o.x"),
    ("1da", "texture1d_array", "gid.x + a.o.x, gid.y"),
    ("2d", "texture2d", "gid.xy + a.o"),
    ("2da", "texture2d_array", "gid.xy + a.o, gid.z"),
    ("3d", "texture3d", "uint3(gid.xy + a.o, gid.z)"),
];

fn source() -> String {
    let mut s = String::from(
        "#include <metal_stdlib>\nusing namespace metal;\n\
         struct BufArgs { device uint *p; uint n; uint v; };\n\
         kernel void clear_buffer(constant BufArgs &a [[buffer(0)]], uint i [[thread_position_in_grid]]) { if (i < a.n) a.p[i] = a.v; }\n\
         // Typed buffer views: a pattern of k words (k = 2, 3, 4), or of k bytes when the view isn't word-aligned.\n\
         struct PatArgs { device uint *p; uint n; uint k; uint v[4]; };\n\
         kernel void clear_buffer_pat(constant PatArgs &a [[buffer(0)]], uint i [[thread_position_in_grid]]) { if (i < a.n) a.p[i] = a.v[i % a.k]; }\n\
         struct ByteArgs { device uchar *p; uint n; uint k; uchar v[16]; };\n\
         kernel void clear_buffer_bytes(constant ByteArgs &a [[buffer(0)]], uint i [[thread_position_in_grid]]) { if (i < a.n) a.p[i] = a.v[i % a.k]; }\n\
         struct QueryArgs { device ulong *p; };\n\
         struct Patch { uint src; uint dst; uint words; uint pad; };\n\
         struct MultiArgs { device const uint *src; device uint *dst; device const uint *count; device const uint *root; device uint *tlab;\n\
                            uint stride; uint rec; uint max; uint zero; uint draw; uint has_count; uint root_words; uint npatch; Patch p[8]; };\n\
         // ExecuteIndirect: per command i, the draw/dispatch arguments (no-op past the GPU-side count)\n\
         // and a copy of the root arguments with the record's root constants/descriptors patched in.\n\
         kernel void indirect_multi(constant MultiArgs &a [[buffer(0)]], uint i [[thread_position_in_grid]]) {\n\
             if (i >= a.max) return;\n\
             device const uint *r = a.src + i * a.stride;\n\
             for (uint w = 0; w < a.rec; w++) a.dst[i * a.rec + w] = r[a.draw + w];\n\
             uint n = a.has_count ? min(*a.count, a.max) : a.max;\n\
             if (i >= n) a.dst[i * a.rec + a.zero] = 0;\n\
             if (a.root_words == 0) return;\n\
             device uint *t = a.tlab + i * a.root_words;\n\
             for (uint w = 0; w < a.root_words; w++) t[w] = a.root[w];\n\
             if (i >= n) return;\n\
             for (uint k = 0; k < a.npatch; k++)\n\
                 for (uint w = 0; w < a.p[k].words; w++) t[a.p[k].dst + w] = r[a.p[k].src + w];\n\
         }\n\
         kernel void query_bool(constant QueryArgs &a [[buffer(0)]]) { *a.p = *a.p != 0 ? 1 : 0; }\n\
         struct QueryAddArgs { device const ulong *src; device ulong *dst; };\n\
         kernel void query_add(constant QueryAddArgs &a [[buffer(0)]]) { *a.dst += *a.src; }\n\
         /* Pipeline-statistics queries (queue.rs pstats_*): counts known when encoding are added\n\
            with pstats_add; ExecuteIndirect draws/dispatches are summed from their records on the\n\
            GPU by pstats_indirect (the idea of Mesa's Asahi hk_ia_update / libagx geometry.cl,\n\
            MIT). Words: D3D12_QUERY_DATA_PIPELINE_STATISTICS order. */\n\
         struct PStatsAddArgs { device const ulong *src; device ulong *dst; uint n; };\n\
         kernel void pstats_add(constant PStatsAddArgs &a [[buffer(0)]]) { for (uint i = 0; i < a.n; i++) a.dst[i] += a.src[i]; }\n\
         static uint pstats_prims(uint t, uint n) {\n\
             switch (t) {\n\
             case 1: return n; case 2: return n / 2; case 3: return n > 1 ? n - 1 : 0;\n\
             case 4: return n / 3; case 5: return n > 2 ? n - 2 : 0; case 10: return n / 4;\n\
             case 11: return n > 3 ? n - 3 : 0; case 12: return n / 6; case 13: return n >= 6 ? (n - 4) / 2 : 0;\n\
             default: return t >= 33 && t <= 64 ? n / (t - 32) : 0;\n\
             }\n\
         }\n\
         /* mode 0: draw records (count, instances, ...), 2: dispatch records (x, y, z); a record is\n\
            a no-op past *count when count is set. flags bit 0: GS, bit 1: tessellation. */\n\
         struct PStatsIndirectArgs { device const uint *rec; device ulong *q; device const uint *count; uint stride; uint n; uint mode; uint topo; uint flags; uint tg; };\n\
         kernel void pstats_indirect(constant PStatsIndirectArgs &a [[buffer(0)]]) {\n\
             uint n = a.count ? min(*a.count, a.n) : a.n;\n\
             ulong v = 0, p = 0, cs = 0;\n\
             for (uint i = 0; i < n; i++) {\n\
                 device const uint *r = a.rec + i * a.stride;\n\
                 if (a.mode == 2) cs += ulong(r[0]) * r[1] * r[2] * a.tg;\n\
                 else { v += ulong(r[0]) * r[1]; p += ulong(pstats_prims(a.topo, r[0])) * r[1]; }\n\
             }\n\
             if (a.mode == 2) { a.q[10] += cs; return; }\n\
             a.q[0] += v; a.q[1] += p; a.q[2] += v; a.q[5] += p; a.q[6] += p;\n\
             if (a.flags & 1) a.q[3] += p;\n\
             if (a.flags & 2) a.q[8] += p;\n\
         }\n\
         /* Occlusion-query work deferred while a render pass stayed open, in recording order:\n\
            0 zero `size` bytes at a, 1 *b += *a (segment into query), 2 *a = *a != 0. */\n\
         struct QOp { uint kind; uint size; device ulong *a; device ulong *b; };\n\
         struct QOpsArgs { device const QOp *ops; uint n; };\n\
         kernel void query_ops(constant QOpsArgs &q [[buffer(0)]]) {\n\
             for (uint i = 0; i < q.n; i++) {\n\
                 QOp o = q.ops[i];\n\
                 if (o.kind == 0) { for (uint w = 0; w < o.size / 8; w++) o.a[w] = 0; }\n\
                 else if (o.kind == 1) { *o.b += *o.a; }\n\
                 else { *o.a = *o.a != 0 ? 1 : 0; }\n\
             }\n\
         }\n\
         /* The same as one record per query and one thread per record (occlusion.rs): the sum of n counters from seg on,\n\
            added to the query's value (flags bit 0) or replacing it, and 0 or 1 for a binary query (bit 1). */\n\
         struct QRec { device ulong *dst; device const ulong *seg; uint n; uint flags; };\n\
         struct QRecArgs { device const QRec *recs; };\n\
         kernel void query_sum(constant QRecArgs &q [[buffer(0)]], uint i [[thread_position_in_grid]]) {\n\
             QRec r = q.recs[i];\n\
             ulong s = (r.flags & 1) ? *r.dst : 0;\n\
             for (uint k = 0; k < r.n; k++) s += r.seg[k];\n\
             *r.dst = (r.flags & 2) ? ulong(s != 0) : s;\n\
         }\n\
         /* Strip draws whose IBStripCutValue isn't Metal's cut (the all-ones value of the index type):\n\
            the indices widened to 32 bits. mode bit 0: 32-bit source; bit 1: 0xffff is the cut.\n\
            Indices past the buffer's end (avail) read as 0, like D3D12's out-of-bounds fetches. */\n\
         struct IndexArgs { device const ushort *s16; device const uint *s32; device uint *dst; uint n; uint avail; uint mode; };\n\
         kernel void index_cut(constant IndexArgs &a [[buffer(0)]], uint i [[thread_position_in_grid]]) {\n\
             if (i >= a.n) return;\n\
             uint v = i >= a.avail ? 0u : (a.mode & 1) ? a.s32[i] : uint(a.s16[i]);\n\
             if ((a.mode & 2) && v == 0xffffu) v = 0xffffffffu;\n\
             a.dst[i] = v;\n\
         }\n\
         struct WriteArgs { device uint *p; uint v; };\n\
         kernel void write_u32(constant WriteArgs &a [[buffer(0)]]) { *a.p = a.v; }\n\
         struct D24Args { device uint *p; uint pitch; uint image; };\n\
         kernel void d24_from_f32(constant D24Args &a [[buffer(0)]], uint3 g [[thread_position_in_grid]]) {\n\
             device uint *q = a.p + g.z * a.image + g.y * a.pitch + g.x;\n\
             float f = clamp(as_type<float>(*q), 0.0f, 1.0f);\n\
             *q = uint(rint(fma(f, 16777216.0f, -f))); /* f * 16777215, rounded once */\n\
         }\n\
         struct F32Args { device const uint *src; device uint *dst; uint pitch; uint image; };\n\
         kernel void f32_from_d24(constant F32Args &a [[buffer(0)]], uint3 g [[thread_position_in_grid]]) {\n\
             uint i = g.z * a.image + g.y * a.pitch + g.x;\n\
             a.dst[i] = as_type<uint>(precise::divide(float(a.src[i] & 0xffffffu), 16777215.0f));\n\
         }\n",
    );
    for (ts, t) in TYPES {
        for (ds, tex, coord) in DIMS {
            s += &format!(
                "struct A_{ts}_{ds} {{ {tex}<{t}, access::write> t; uint2 o; vec<{t}, 4> v; }};\n\
                 kernel void clear_{ts}_{ds}(constant A_{ts}_{ds} &a [[buffer(0)]], uint3 gid [[thread_position_in_grid]]) {{ a.t.write(a.v, {coord}); }}\n"
            );
        }
    }
    s
}

pub struct Kernels {
    lib: Retained<ProtocolObject<dyn MTLLibrary>>,
    states: std::sync::Mutex<std::collections::HashMap<String, Mtl<ProtocolObject<dyn MTLComputePipelineState>>>>,
}
unsafe impl Send for Kernels {}
unsafe impl Sync for Kernels {}

impl Kernels {
    pub fn new(device: &Device) -> Result<Kernels, String> {
        let lib = device
            .mtl
            .newLibraryWithSource_options_error(&NSString::from_str(&source()), None)
            .map_err(|e| format!("clear kernels: {e:?}"))?;
        Ok(Kernels { lib, states: Default::default() })
    }

    pub fn pipeline(&self, device: &Device, name: &str) -> Option<Retained<ProtocolObject<dyn MTLComputePipelineState>>> {
        let mut m = self.states.lock().unwrap();
        if let Some(p) = m.get(name) {
            return Some(p.0.clone());
        }
        let f = self.lib.newFunctionWithName(&NSString::from_str(name))?;
        let p = device.mtl.newComputePipelineStateWithFunction_error(&f).ok()?;
        m.insert(name.into(), Mtl(p.clone()));
        Some(p)
    }
}

/// Buffer clears. Raw and structured views (elem_bytes 0) fill every 32-bit word with values[0].
/// Typed views repeat one packed element: per word when the view is word-aligned (the element
/// repeated up to a whole number of words: 1 and 2-byte elements fill a word, 8/12/16-byte ones
/// span 2-4 words), per byte otherwise.
fn plan_buffer(c: &wire::m4dx_cmd_clear_uav) -> Option<(String, Vec<u8>, MTLSize)> {
    let e = c.elem_bytes as usize;
    let mut v = [0u8; 16];
    for (i, w) in c.values.iter().enumerate() {
        v[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    let words = c.buffer_va % 4 == 0 && c.buffer_size % 4 == 0;
    if e == 0 || (e == 4 && words) {
        let n = (c.buffer_size / 4) as u32;
        let mut a = Vec::with_capacity(16);
        a.extend_from_slice(&c.buffer_va.to_le_bytes());
        a.extend_from_slice(&n.to_le_bytes());
        a.extend_from_slice(&c.values[0].to_le_bytes());
        return Some(("clear_buffer".into(), a, MTLSize { width: n as _, height: 1, depth: 1 }));
    }
    if !matches!(e, 1 | 2 | 4 | 8 | 12 | 16) {
        return None;
    }
    let mut a = Vec::with_capacity(32);
    a.extend_from_slice(&c.buffer_va.to_le_bytes());
    if words {
        // Repeat 1/2-byte elements to fill a word.
        let k = e.max(4);
        let mut p = [0u8; 16];
        for i in 0..k {
            p[i] = v[i % e];
        }
        let n = (c.buffer_size / 4) as u32;
        a.extend_from_slice(&n.to_le_bytes());
        a.extend_from_slice(&((k / 4) as u32).to_le_bytes());
        a.extend_from_slice(&p);
        return Some(("clear_buffer_pat".into(), a, MTLSize { width: n as _, height: 1, depth: 1 }));
    }
    let n = c.buffer_size as u32;
    a.extend_from_slice(&n.to_le_bytes());
    a.extend_from_slice(&(e as u32).to_le_bytes());
    a.extend_from_slice(&v);
    Some(("clear_buffer_bytes".into(), a, MTLSize { width: n as _, height: 1, depth: 1 }))
}

/// Kernel name, argument bytes (to put in an argument buffer) and grid for a clear.
pub fn plan(c: &wire::m4dx_cmd_clear_uav, tex: Option<&crate::device::Texture>) -> Option<(String, Vec<u8>, MTLSize)> {
    if c.texture == 0 {
        return plan_buffer(c);
    }
    let t = tex?;
    let ts = match c.comp {
        wire::M4DX_CLEAR_UINT => "u",
        wire::M4DX_CLEAR_SINT => "i",
        _ => "f",
    };
    let (w, h, d) = ((t.width >> c.mip).max(1), (t.height >> c.mip).max(1), (t.depth >> c.mip).max(1));
    let slices = if c.slices == 0 { t.array.saturating_sub(c.first_slice).max(1) } else { c.slices };
    // A clear rect (D3D12 clamps it to the view): its origin, and the extent in place of w, h.
    let (ox, oy, w, h) = if c.rect_w > 0 {
        let x0 = (c.x.max(0) as u32).min(w);
        let y0 = (c.y.max(0) as u32).min(h);
        let x1 = (c.x.max(0) as u32).saturating_add(c.rect_w).min(w);
        let y1 = (c.y.max(0) as u32).saturating_add(c.rect_h).min(h);
        (x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0))
    } else {
        (0, 0, w, h)
    };
    let (ds, grid) = match c.view_type {
        // The view is an array all the same (device::view_mtl_type).
        wire::M4DX_VIEW_2D if crate::msc::texture_arrays() => ("2da", (w, h, 1)),
        wire::M4DX_VIEW_1D if crate::msc::texture_arrays() && crate::dxilconv::tex1d_as_2d() => ("2da", (w, 1, 1)),
        // 1D views are 2D views of height-1 textures (device::view_mtl_type) when the shaders
        // get the TEX1D_AS_2D rewrite.
        wire::M4DX_VIEW_1D if crate::dxilconv::tex1d_as_2d() => ("2d", (w, 1, 1)),
        wire::M4DX_VIEW_1D_ARRAY if crate::dxilconv::tex1d_as_2d() => ("2da", (w, 1, slices)),
        wire::M4DX_VIEW_1D => ("1d", (w, 1, 1)),
        wire::M4DX_VIEW_1D_ARRAY => ("1da", (w, slices, 1)),
        wire::M4DX_VIEW_2D_ARRAY => ("2da", (w, h, slices)),
        wire::M4DX_VIEW_3D => ("3d", (w, h, d)),
        _ => ("2d", (w, h, 1)),
    };
    let mut a = Vec::with_capacity(32);
    a.extend_from_slice(&c.view_id.to_le_bytes());
    a.extend_from_slice(&ox.to_le_bytes()); // uint2 origin, then vec<T,4> 16-byte aligned
    a.extend_from_slice(&oy.to_le_bytes());
    for v in c.values {
        a.extend_from_slice(&v.to_le_bytes());
    }
    Some((format!("clear_{ts}_{ds}"), a, MTLSize { width: grid.0 as _, height: grid.1 as _, depth: grid.2 as _ }))
}

/// Render pipelines for ClearRenderTargetView / ClearDepthStencilView with rects: a full-screen
/// triangle under a scissor, writing the clear colour or depth (and stencil via the reference value).
const RENDER_SRC: &str = "#include <metal_stdlib>\nusing namespace metal;\n\
    struct ClearArgs { float4 f; uint4 u; float depth; };\n\
    struct VOut { float4 pos [[position]]; };\n\
    vertex VOut clear_vs(uint vid [[vertex_id]], constant ClearArgs &a [[buffer(0)]]) {\n\
        float2 p = float2((vid << 1) & 2, vid & 2);\n\
        VOut o; o.pos = float4(p * 2.0 - 1.0, a.depth, 1.0); return o;\n\
    }\n\
    fragment float4 clear_fs_f(constant ClearArgs &a [[buffer(0)]]) { return a.f; }\n\
    fragment uint4 clear_fs_u(constant ClearArgs &a [[buffer(0)]]) { return a.u; }\n\
    fragment int4 clear_fs_i(constant ClearArgs &a [[buffer(0)]]) { return as_type<int4>(a.u); }\n";

/// Bytes of `ClearArgs` for a colour (as float and as integer, per the RTV format's type) and depth.
/// `rgba` already converted for the format (formats::clear_color).
pub fn rect_args(rgba: [f64; 4], signed: bool, depth: f32) -> Vec<u8> {
    let mut a = Vec::with_capacity(48);
    for v in rgba {
        a.extend_from_slice(&(v as f32).to_le_bytes());
    }
    for v in rgba {
        let u = if signed { v as i32 as u32 } else { v as u32 };
        a.extend_from_slice(&u.to_le_bytes());
    }
    a.extend_from_slice(&depth.to_le_bytes());
    a.extend_from_slice(&[0u8; 12]);
    a
}

pub struct RectClears {
    lib: Retained<ProtocolObject<dyn MTLLibrary>>,
    pipelines: std::sync::Mutex<std::collections::HashMap<(usize, usize, usize, usize), Mtl<ProtocolObject<dyn MTLRenderPipelineState>>>>,
    depth_states: std::sync::Mutex<std::collections::HashMap<(bool, bool), Mtl<ProtocolObject<dyn MTLDepthStencilState>>>>,
}
unsafe impl Send for RectClears {}
unsafe impl Sync for RectClears {}

impl RectClears {
    pub fn new(device: &Device) -> Result<RectClears, String> {
        let lib = device
            .mtl
            .newLibraryWithSource_options_error(&NSString::from_str(RENDER_SRC), None)
            .map_err(|e| format!("rect clear shaders: {e:?}"))?;
        Ok(RectClears { lib, pipelines: Default::default(), depth_states: Default::default() })
    }

    /// Pipeline for one colour attachment (`color`), or a depth/stencil-only pass (`color` Invalid).
    pub fn pipeline(&self, device: &Device, color: MTLPixelFormat, depth: MTLPixelFormat, stencil: MTLPixelFormat, samples: usize) -> Option<Retained<ProtocolObject<dyn MTLRenderPipelineState>>> {
        let key = (color.0, depth.0, stencil.0, samples);
        let mut m = self.pipelines.lock().unwrap();
        if let Some(p) = m.get(&key) {
            return Some(p.0.clone());
        }
        let d = MTLRenderPipelineDescriptor::new();
        let vs = self.lib.newFunctionWithName(&NSString::from_str("clear_vs"))?;
        d.setVertexFunction(Some(&vs));
        if color != MTLPixelFormat::Invalid {
            let fs = match crate::formats::component_kind(color) {
                'u' => "clear_fs_u",
                'i' => "clear_fs_i",
                _ => "clear_fs_f",
            };
            let f = self.lib.newFunctionWithName(&NSString::from_str(fs))?;
            d.setFragmentFunction(Some(&f));
            unsafe { d.colorAttachments().objectAtIndexedSubscript(0) }.setPixelFormat(color);
        }
        d.setDepthAttachmentPixelFormat(depth);
        d.setStencilAttachmentPixelFormat(stencil);
        d.setRasterSampleCount(samples.max(1));
        d.setSupportIndirectCommandBuffers(false);
        let p = device.mtl.newRenderPipelineStateWithDescriptor_error(&d).ok()?;
        m.insert(key, Mtl(p.clone()));
        Some(p)
    }

    /// Depth-stencil state writing depth and/or stencil (the stencil reference value) everywhere.
    pub fn depth_state(&self, device: &Device, depth: bool, stencil: bool) -> Option<Retained<ProtocolObject<dyn MTLDepthStencilState>>> {
        let mut m = self.depth_states.lock().unwrap();
        if let Some(s) = m.get(&(depth, stencil)) {
            return Some(s.0.clone());
        }
        let d = MTLDepthStencilDescriptor::new();
        d.setDepthCompareFunction(MTLCompareFunction::Always);
        d.setDepthWriteEnabled(depth);
        if stencil {
            let s = MTLStencilDescriptor::new();
            s.setStencilCompareFunction(MTLCompareFunction::Always);
            s.setDepthStencilPassOperation(MTLStencilOperation::Replace);
            s.setStencilFailureOperation(MTLStencilOperation::Replace);
            s.setDepthFailureOperation(MTLStencilOperation::Replace);
            s.setWriteMask(0xff);
            d.setFrontFaceStencil(Some(&s));
            d.setBackFaceStencil(Some(&s));
        }
        let st = device.mtl.newDepthStencilStateWithDescriptor(&d)?;
        m.insert((depth, stencil), Mtl(st.clone()));
        Some(st)
    }
}
