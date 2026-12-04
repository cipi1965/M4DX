// SPDX-License-Identifier: LGPL-3.0-or-later
//! Shader resolves: the D3D12 resolve modes Metal's resolve store actions can't do. Metal resolves
//! colour only by averaging and depth only by sample 0/min/max, so MIN/MAX colour resolves and
//! every depth resolve (D3D12 AVERAGE included) run as a full-screen draw into the destination that
//! reads each sample of the source.
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::*;

use crate::device::{Device, Mtl};

/// D3D12_RESOLVE_MODE values the shaders implement.
pub const MODE_MIN: u32 = 1;
pub const MODE_MAX: u32 = 2;
pub const MODE_AVERAGE: u32 = 3;

const SRC: &str = r#"#include <metal_stdlib>
using namespace metal;
struct VOut { float4 pos [[position]]; };
vertex VOut resolve_vs(uint vid [[vertex_id]]) {
    float2 p = float2((vid << 1) & 2, vid & 2);
    VOut o; o.pos = float4(p * 2.0 - 1.0, 0.0, 1.0); return o;
}
// offset: source pixel = destination pixel + offset.
#define ARGS(T) struct Args_##T { T t; int2 offset; uint mode; uint slice; };
#define READ_MS(coord, s) a.t.read(coord, s)
#define READ_MSA(coord, s) a.t.read(coord, a.slice, s)
#define RESOLVE(name, TEX, OUT, READ, AVG)                                                      \
ARGS(TEX)                                                                                     \
fragment OUT name(VOut in [[stage_in]], constant Args_##TEX &a [[buffer(0)]]) {               \
    uint2 c = uint2(int2(in.pos.xy) + a.offset);                                                \
    uint n = a.t.get_num_samples();                                                             \
    auto v = READ(c, 0);                                                                        \
    auto sum = AVG(v);                                                                          \
    for (uint s = 1; s < n; s++) {                                                              \
        auto x = READ(c, s);                                                                    \
        v = a.mode == 1 ? min(v, x) : a.mode == 2 ? max(v, x) : v;                              \
        sum += AVG(x);                                                                          \
    }                                                                                           \
    return a.mode == 3 ? OUT(sum / decltype(sum)(n)) : OUT(v);                                  \
}
#define F(x) float4(x)
#define I(x) (x)
#define D(x) float(x)
typedef texture2d_ms<float> tf; typedef texture2d_ms<int> ti; typedef texture2d_ms<uint> tu; typedef depth2d_ms<float> td;
typedef texture2d_ms_array<float> taf; typedef texture2d_ms_array<int> tai; typedef texture2d_ms_array<uint> tau; typedef depth2d_ms_array<float> tad;
RESOLVE(resolve_f, tf, float4, READ_MS, F)
RESOLVE(resolve_i, ti, int4, READ_MS, I)
RESOLVE(resolve_u, tu, uint4, READ_MS, I)
RESOLVE(resolve_fa, taf, float4, READ_MSA, F)
RESOLVE(resolve_ia, tai, int4, READ_MSA, I)
RESOLVE(resolve_ua, tau, uint4, READ_MSA, I)
struct DOut { float d [[depth(any)]]; };
#define DEPTH(name, TEX, READ)                                                                  \
ARGS(TEX)                                                                                     \
fragment DOut name(VOut in [[stage_in]], constant Args_##TEX &a [[buffer(0)]]) {              \
    uint2 c = uint2(int2(in.pos.xy) + a.offset);                                                \
    uint n = a.t.get_num_samples();                                                             \
    float v = READ(c, 0), sum = v;                                                              \
    for (uint s = 1; s < n; s++) {                                                              \
        float x = READ(c, s);                                                                   \
        v = a.mode == 1 ? min(v, x) : a.mode == 2 ? max(v, x) : v;                              \
        sum += x;                                                                               \
    }                                                                                           \
    DOut o; o.d = a.mode == 3 ? sum / float(n) : v; return o;                                   \
}
DEPTH(resolve_d, td, READ_MS)
DEPTH(resolve_da, tad, READ_MSA)
// Stencil: the source through an X32_Stencil8 view (Args_tu/Args_tau from the uint resolves).
struct SOut { uint s [[stencil]]; };
#define STENCIL(name, TEX, READ)                                                                \
fragment SOut name(VOut in [[stage_in]], constant Args_##TEX &a [[buffer(0)]]) {              \
    uint2 c = uint2(int2(in.pos.xy) + a.offset);                                                \
    uint n = a.t.get_num_samples();                                                             \
    uint v = READ(c, 0).r;                                                                      \
    for (uint s = 1; s < n; s++) {                                                              \
        uint x = READ(c, s).r;                                                                  \
        v = a.mode == 2 ? max(v, x) : min(v, x);                                                \
    }                                                                                           \
    SOut o; o.s = v; return o;                                                                  \
}
STENCIL(resolve_s, tu, READ_MS)
STENCIL(resolve_sa, tau, READ_MSA)
"#;

/// Flag in m4dx_cmd_resolve.mode: resolve the stencil plane.
pub const STENCIL_PLANE: u32 = 0x100;

pub struct Resolves {
    lib: Retained<ProtocolObject<dyn MTLLibrary>>,
    /// (fragment function name, destination format) -> pipeline.
    pipelines: std::sync::Mutex<std::collections::HashMap<(&'static str, usize), Mtl<ProtocolObject<dyn MTLRenderPipelineState>>>>,
    depth_write: Mtl<ProtocolObject<dyn MTLDepthStencilState>>,
    stencil_write: Mtl<ProtocolObject<dyn MTLDepthStencilState>>,
}
unsafe impl Send for Resolves {}
unsafe impl Sync for Resolves {}

impl Resolves {
    pub fn new(device: &Device) -> Result<Resolves, String> {
        let lib = device.mtl.newLibraryWithSource_options_error(&NSString::from_str(SRC), None).map_err(|e| format!("resolve shaders: {e:?}"))?;
        let d = MTLDepthStencilDescriptor::new();
        d.setDepthCompareFunction(MTLCompareFunction::Always);
        d.setDepthWriteEnabled(true);
        let depth_write = device.mtl.newDepthStencilStateWithDescriptor(&d).ok_or("resolve depth state")?;
        let d = MTLDepthStencilDescriptor::new();
        d.setDepthCompareFunction(MTLCompareFunction::Always);
        let s = MTLStencilDescriptor::new();
        s.setStencilCompareFunction(MTLCompareFunction::Always);
        s.setDepthStencilPassOperation(MTLStencilOperation::Replace);
        s.setWriteMask(0xff);
        d.setFrontFaceStencil(Some(&s));
        d.setBackFaceStencil(Some(&s));
        let stencil_write = device.mtl.newDepthStencilStateWithDescriptor(&d).ok_or("resolve stencil state")?;
        Ok(Resolves { lib, pipelines: Default::default(), depth_write: Mtl(depth_write), stencil_write: Mtl(stencil_write) })
    }

    pub fn depth_state(&self, stencil: bool) -> &ProtocolObject<dyn MTLDepthStencilState> {
        if stencil { &self.stencil_write } else { &self.depth_write }
    }

    /// Pipeline resolving a source of `array` type into `dst` (a colour or depth format).
    pub fn pipeline(&self, device: &Device, dst: MTLPixelFormat, array: bool, stencil: bool) -> Option<Retained<ProtocolObject<dyn MTLRenderPipelineState>>> {
        let depth = crate::formats::is_depth(dst);
        let name: &'static str = match (depth, crate::formats::component_kind(dst), array) {
            _ if stencil => if array { "resolve_sa" } else { "resolve_s" },
            (true, _, false) => "resolve_d",
            (true, _, true) => "resolve_da",
            (_, 'i', false) => "resolve_i",
            (_, 'i', true) => "resolve_ia",
            (_, 'u', false) => "resolve_u",
            (_, 'u', true) => "resolve_ua",
            (_, _, false) => "resolve_f",
            (_, _, true) => "resolve_fa",
        };
        let key = (name, dst.0);
        let mut m = self.pipelines.lock().unwrap();
        if let Some(p) = m.get(&key) {
            return Some(p.0.clone());
        }
        let d = MTLRenderPipelineDescriptor::new();
        let vs = self.lib.newFunctionWithName(&NSString::from_str("resolve_vs"))?;
        let fs = self.lib.newFunctionWithName(&NSString::from_str(name))?;
        d.setVertexFunction(Some(&vs));
        d.setFragmentFunction(Some(&fs));
        if depth {
            d.setDepthAttachmentPixelFormat(dst);
            if dst == MTLPixelFormat::Depth32Float_Stencil8 {
                d.setStencilAttachmentPixelFormat(dst);
            }
        } else {
            unsafe { d.colorAttachments().objectAtIndexedSubscript(0) }.setPixelFormat(dst);
        }
        let p = match device.mtl.newRenderPipelineStateWithDescriptor_error(&d) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("m4dx: resolve pipeline {name} {dst:?}: {e:?}");
                return None;
            }
        };
        m.insert(key, Mtl(p.clone()));
        Some(p)
    }
}

/// Bytes of the shaders' Args: source texture, offset (source = destination + offset), mode, slice.
pub fn args(src: &ProtocolObject<dyn MTLTexture>, offset: (i32, i32), mode: u32, slice: u32) -> [u8; 24] {
    let mut a = [0u8; 24];
    a[0..8].copy_from_slice(&src.gpuResourceID().to_raw().to_le_bytes());
    a[8..12].copy_from_slice(&offset.0.to_le_bytes());
    a[12..16].copy_from_slice(&offset.1.to_le_bytes());
    a[16..20].copy_from_slice(&mode.to_le_bytes());
    a[20..24].copy_from_slice(&slice.to_le_bytes());
    a
}
