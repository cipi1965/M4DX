// SPDX-License-Identifier: LGPL-2.1-or-later
//! Root signatures and graphics pipeline states.
//!
//! Shaders go through Metal Shader Converter (DXIL -> Metal IR). MSC's binding model is used as is
//! (research/p2.md): top-level argument buffer at buffer 2, vertex buffers at 6 + slot with
//! Metal vertex fetch, attribute index taken from MSC's reflection of the vertex shader.
use std::sync::Arc;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::*;

use crate::device::{Device, Mtl};
use crate::formats::mtl_format;
use crate::msc::{self, *};
use crate::wire;

pub const VERTEX_BUFFER_BASE: usize = 6; // kIRVertexBufferBindPoint
pub const STAGE_IN_ATTRIBUTE_BASE: usize = 11; // kIRStageInAttributeStartIndex
pub const MAX_VERTEX_BUFFERS: usize = 31 - VERTEX_BUFFER_BASE; // argument table holds 31 buffers

pub struct RootSig {
    pub ir: msc::RootSignature,
    /// Byte offset of each root parameter in MSC's top-level argument buffer.
    pub offsets: Vec<u32>,
    /// Size in bytes of the top-level argument buffer.
    pub tlab_size: u32,
}

/// MSC lays the top-level argument buffer out in root-parameter order: a descriptor table or a
/// root descriptor is one 8-byte GPU address (8-byte aligned), 32-bit constants are packed
/// 4-byte values.
fn tlab_layout(params: &[wire::m4dx_root_param]) -> (Vec<u32>, u32) {
    let mut off = 0u32;
    let mut offsets = Vec::with_capacity(params.len());
    for p in params {
        let (size, align) = if p.type_ == 1 { (4 * p.num_values, 4) } else { (8, 8) };
        off = off.next_multiple_of(align);
        offsets.push(off);
        off += size;
    }
    (offsets, off.next_multiple_of(8))
}

impl RootSig {
    pub fn create(p: &wire::m4dx_rootsig_create_params) -> Result<RootSig, String> {
        let params: &[wire::m4dx_root_param] = slice(p.params, p.param_count);
        let ranges: &[wire::m4dx_root_range] = slice(p.ranges, p.range_count);
        let samplers: &[wire::m4dx_static_sampler] = slice(p.samplers, p.sampler_count);
        let mut ir_ranges: Vec<Vec<IRDescriptorRange1>> = Vec::new();
        for rp in params {
            let mut v = Vec::new();
            if rp.type_ == 0 {
                let r = ranges.get(rp.first_range as usize..(rp.first_range + rp.range_count) as usize).ok_or("bad range index")?;
                for d in r {
                    v.push(IRDescriptorRange1 {
                        RangeType: d.type_ as _,
                        NumDescriptors: d.count,
                        BaseShaderRegister: d.base_register,
                        RegisterSpace: d.space,
                        Flags: d.flags as _,
                        OffsetInDescriptorsFromTableStart: d.offset,
                    });
                }
            }
            ir_ranges.push(v);
        }
        let mut ir_params: Vec<IRRootParameter1> = Vec::new();
        for (i, rp) in params.iter().enumerate() {
            let mut q: IRRootParameter1 = unsafe { std::mem::zeroed() };
            q.ParameterType = rp.type_ as _;
            q.ShaderVisibility = rp.visibility as _;
            match rp.type_ {
                0 => {
                    q.__bindgen_anon_1.DescriptorTable =
                        IRRootDescriptorTable1 { NumDescriptorRanges: ir_ranges[i].len() as u32, pDescriptorRanges: ir_ranges[i].as_mut_ptr() }
                }
                1 => {
                    q.__bindgen_anon_1.Constants =
                        IRRootConstants { ShaderRegister: rp.shader_register, RegisterSpace: rp.space, Num32BitValues: rp.num_values }
                }
                _ => {
                    q.__bindgen_anon_1.Descriptor =
                        IRRootDescriptor1 { ShaderRegister: rp.shader_register, RegisterSpace: rp.space, Flags: rp.flags as _ }
                }
            }
            ir_params.push(q);
        }
        // m4dx_static_sampler has exactly the D3D12/IR static sampler layout.
        let mut ir_samplers: Vec<IRStaticSamplerDescriptor> =
            samplers.iter().map(|s| unsafe { std::mem::transmute_copy::<wire::m4dx_static_sampler, IRStaticSamplerDescriptor>(s) }).collect();
        let mut desc: IRVersionedRootSignatureDescriptor = unsafe { std::mem::zeroed() };
        desc.version = IRRootSignatureVersion_1_1 as _;
        desc.__bindgen_anon_1.desc_1_1 = IRRootSignatureDescriptor1 {
            NumParameters: ir_params.len() as u32,
            pParameters: ir_params.as_mut_ptr(),
            NumStaticSamplers: ir_samplers.len() as u32,
            pStaticSamplers: ir_samplers.as_mut_ptr(),
            Flags: p.flags as _,
        };
        let ir = msc::get()?.root_signature(&desc)?;
        let (offsets, tlab_size) = tlab_layout(params);
        Ok(RootSig { ir, offsets, tlab_size })
    }
}

fn slice<'a, T>(ptr: u64, n: u32) -> &'a [T] {
    if ptr == 0 || n == 0 { &[] } else { unsafe { std::slice::from_raw_parts(ptr as *const T, n as usize) } }
}

pub struct Pipeline {
    pub state: Mtl<ProtocolObject<dyn MTLRenderPipelineState>>,
    pub depth_stencil: Option<Mtl<ProtocolObject<dyn MTLDepthStencilState>>>,
    pub cull: MTLCullMode,
    pub front_ccw: bool,
    pub fill: MTLTriangleFillMode,
    pub depth_bias: (f32, f32, f32),
    pub depth_clip: bool,
    pub rootsig: Option<Arc<RootSig>>,
    pub needs_draw_params: bool,
}

struct Stage {
    lib: Retained<ProtocolObject<dyn MTLLibrary>>,
    entry: String,
    reflection: serde_json::Value,
    tg_size: [u32; 3],
}

fn convert(device: &Device, code: &[u8], rootsig: Option<&RootSig>) -> Result<Stage, String> {
    // SM 4/5 (FXC) bytecode goes through dxilconv first; MSC only takes DXIL.
    let converted;
    let code = if crate::dxilconv::is_dxbc_bytecode(code) {
        converted = crate::dxilconv::convert(code)?;
        &converted[..]
    } else {
        code
    };
    let c = msc::get()?.convert(code, rootsig.map(|r| &r.ir))?;
    let data = dispatch2::DispatchData::from_bytes(&c.metallib);
    let lib = device.mtl.newLibraryWithData_error(&data).map_err(|e| format!("newLibraryWithData: {e:?}"))?;
    if std::env::var_os("M4DX_DUMP_REFLECTION").is_some() {
        eprintln!("m4dx: reflection {}: {}", c.entry_point, c.reflection_json);
    }
    let reflection = serde_json::from_str(&c.reflection_json).unwrap_or(serde_json::Value::Null);
    Ok(Stage { lib, entry: c.entry_point, reflection, tg_size: c.tg_size })
}

fn vertex_format(dxgi: u32) -> Option<MTLVertexFormat> {
    Some(match dxgi {
        2 => MTLVertexFormat::Float4,          // R32G32B32A32_FLOAT
        3 => MTLVertexFormat::UInt4,           // R32G32B32A32_UINT
        6 => MTLVertexFormat::Float3,          // R32G32B32_FLOAT
        7 => MTLVertexFormat::UInt3,
        10 => MTLVertexFormat::Half4,          // R16G16B16A16_FLOAT
        11 => MTLVertexFormat::UShort4Normalized,
        13 => MTLVertexFormat::Short4Normalized,
        16 => MTLVertexFormat::Float2,         // R32G32_FLOAT
        17 => MTLVertexFormat::UInt2,
        24 => MTLVertexFormat::UInt1010102Normalized, // R10G10B10A2_UNORM
        28 => MTLVertexFormat::UChar4Normalized,      // R8G8B8A8_UNORM
        30 => MTLVertexFormat::UChar4,                // R8G8B8A8_UINT
        31 => MTLVertexFormat::Char4Normalized,       // R8G8B8A8_SNORM
        34 => MTLVertexFormat::Half2,                 // R16G16_FLOAT
        35 => MTLVertexFormat::UShort2Normalized,
        41 => MTLVertexFormat::Float,                 // R32_FLOAT
        42 => MTLVertexFormat::UInt,                  // R32_UINT
        87 => MTLVertexFormat::UChar4Normalized_BGRA, // B8G8R8A8_UNORM
        _ => return None,
    })
}

fn blend_factor(b: u32) -> MTLBlendFactor {
    match b {
        1 => MTLBlendFactor::Zero,
        2 => MTLBlendFactor::One,
        3 => MTLBlendFactor::SourceColor,
        4 => MTLBlendFactor::OneMinusSourceColor,
        5 => MTLBlendFactor::SourceAlpha,
        6 => MTLBlendFactor::OneMinusSourceAlpha,
        7 => MTLBlendFactor::DestinationAlpha,
        8 => MTLBlendFactor::OneMinusDestinationAlpha,
        9 => MTLBlendFactor::DestinationColor,
        10 => MTLBlendFactor::OneMinusDestinationColor,
        11 => MTLBlendFactor::SourceAlphaSaturated,
        14 => MTLBlendFactor::BlendColor,
        15 => MTLBlendFactor::OneMinusBlendColor,
        16 => MTLBlendFactor::Source1Color,
        17 => MTLBlendFactor::OneMinusSource1Color,
        18 => MTLBlendFactor::Source1Alpha,
        19 => MTLBlendFactor::OneMinusSource1Alpha,
        _ => MTLBlendFactor::One,
    }
}

fn blend_op(o: u32) -> MTLBlendOperation {
    match o {
        2 => MTLBlendOperation::Subtract,
        3 => MTLBlendOperation::ReverseSubtract,
        4 => MTLBlendOperation::Min,
        5 => MTLBlendOperation::Max,
        _ => MTLBlendOperation::Add,
    }
}

pub fn compare(f: u32) -> MTLCompareFunction {
    match f {
        1 => MTLCompareFunction::Never,
        2 => MTLCompareFunction::Less,
        3 => MTLCompareFunction::Equal,
        4 => MTLCompareFunction::LessEqual,
        5 => MTLCompareFunction::Greater,
        6 => MTLCompareFunction::NotEqual,
        7 => MTLCompareFunction::GreaterEqual,
        _ => MTLCompareFunction::Always,
    }
}

fn stencil_op(o: u32) -> MTLStencilOperation {
    match o {
        2 => MTLStencilOperation::Zero,
        3 => MTLStencilOperation::Replace,
        4 => MTLStencilOperation::IncrementClamp,
        5 => MTLStencilOperation::DecrementClamp,
        6 => MTLStencilOperation::Invert,
        7 => MTLStencilOperation::IncrementWrap,
        8 => MTLStencilOperation::DecrementWrap,
        _ => MTLStencilOperation::Keep,
    }
}

fn has_stencil(f: MTLPixelFormat) -> bool {
    f == MTLPixelFormat::Depth32Float_Stencil8 || f == MTLPixelFormat::Stencil8
}

impl Pipeline {
    pub fn create(device: &Arc<Device>, p: &wire::m4dx_pipeline_create_graphics_params, rootsig: Option<Arc<RootSig>>) -> Result<Pipeline, String> {
        let vs_code: &[u8] = slice(p.vs, p.vs_size as u32);
        let ps_code: &[u8] = slice(p.ps, p.ps_size as u32);
        if vs_code.is_empty() {
            return Err("no vertex shader".into());
        }
        let vs = convert(device, vs_code, rootsig.as_deref())?;
        let ps = if ps_code.is_empty() { None } else { Some(convert(device, ps_code, rootsig.as_deref())?) };

        let d = MTLRenderPipelineDescriptor::new();
        let vfn = vs.lib.newFunctionWithName(&NSString::from_str(&vs.entry)).ok_or("vertex entry point missing")?;
        d.setVertexFunction(Some(&vfn));
        if let Some(ps) = &ps {
            let f = ps.lib.newFunctionWithName(&NSString::from_str(&ps.entry)).ok_or("fragment entry point missing")?;
            d.setFragmentFunction(Some(&f));
        }

        // Vertex fetch: match D3D12 input elements to MSC's reflected attribute indices by name.
        let state = &vs.reflection["state"];
        let needs_draw_params = state["needs_draw_params"].as_bool().unwrap_or(false);
        let inputs: &[wire::m4dx_input_element] = slice(p.input, p.input_count);
        if let Some(attrs) = state["vertex_inputs"].as_array() {
            let vd = MTLVertexDescriptor::new();
            for a in attrs {
                let name = a["name"].as_str().unwrap_or("");
                let index = a["index"].as_u64().unwrap_or(0) as usize;
                let Some(e) = inputs.iter().find(|e| cstr(&e.semantic).eq_ignore_ascii_case(name)) else {
                    return Err(format!("vertex input '{name}' not in the input layout"));
                };
                if e.slot as usize >= MAX_VERTEX_BUFFERS {
                    return Err(format!("input slot {} beyond {}", e.slot, MAX_VERTEX_BUFFERS));
                }
                let fmt = vertex_format(e.format).ok_or_else(|| format!("vertex format {} unsupported", e.format))?;
                let buffer = VERTEX_BUFFER_BASE + e.slot as usize;
                let att = unsafe { vd.attributes().objectAtIndexedSubscript(STAGE_IN_ATTRIBUTE_BASE + index) };
                att.setFormat(fmt);
                unsafe {
                    att.setOffset(e.offset as _);
                    att.setBufferIndex(buffer);
                }
                let layout = unsafe { vd.layouts().objectAtIndexedSubscript(buffer) };
                unsafe { layout.setStride(MTLBufferLayoutStrideDynamic) };
                if e.per_instance != 0 {
                    layout.setStepFunction(MTLVertexStepFunction::PerInstance);
                    unsafe { layout.setStepRate(e.step_rate.max(1) as _) };
                }
            }
            d.setVertexDescriptor(Some(&vd));
        }

        for i in 0..(p.rt_count as usize).min(8) {
            let Some(fmt) = mtl_format(p.rt_formats[i]) else { continue };
            let ca = unsafe { d.colorAttachments().objectAtIndexedSubscript(i) };
            ca.setPixelFormat(fmt);
            let b = &p.blend[i];
            ca.setWriteMask(MTLColorWriteMask(
                (if b.write_mask & 1 != 0 { MTLColorWriteMask::Red.0 } else { 0 })
                    | (if b.write_mask & 2 != 0 { MTLColorWriteMask::Green.0 } else { 0 })
                    | (if b.write_mask & 4 != 0 { MTLColorWriteMask::Blue.0 } else { 0 })
                    | (if b.write_mask & 8 != 0 { MTLColorWriteMask::Alpha.0 } else { 0 }),
            ));
            if b.enable != 0 {
                ca.setBlendingEnabled(true);
                ca.setSourceRGBBlendFactor(blend_factor(b.src));
                ca.setDestinationRGBBlendFactor(blend_factor(b.dst));
                ca.setRgbBlendOperation(blend_op(b.op));
                ca.setSourceAlphaBlendFactor(blend_factor(b.src_alpha));
                ca.setDestinationAlphaBlendFactor(blend_factor(b.dst_alpha));
                ca.setAlphaBlendOperation(blend_op(b.op_alpha));
            }
        }
        let depth_fmt = mtl_format(p.dsv_format);
        if let Some(f) = depth_fmt {
            d.setDepthAttachmentPixelFormat(f);
            if has_stencil(f) {
                d.setStencilAttachmentPixelFormat(f);
            }
        }
        d.setRasterSampleCount(p.sample_count.max(1) as _);
        d.setAlphaToCoverageEnabled(p.alpha_to_coverage != 0);
        unsafe {
            d.setInputPrimitiveTopology(match p.topology_type {
                1 => MTLPrimitiveTopologyClass::Point,
                2 => MTLPrimitiveTopologyClass::Line,
                3 => MTLPrimitiveTopologyClass::Triangle,
                _ => MTLPrimitiveTopologyClass::Unspecified,
            })
        };
        let state = device.mtl.newRenderPipelineStateWithDescriptor_error(&d).map_err(|e| format!("pipeline: {e:?}"))?;

        let depth_stencil = if depth_fmt.is_some() {
            let dd = MTLDepthStencilDescriptor::new();
            if p.depth_enable != 0 {
                dd.setDepthCompareFunction(compare(p.depth_func));
                dd.setDepthWriteEnabled(p.depth_write != 0);
            }
            if p.stencil_enable != 0 {
                for (front, s) in [(true, &p.stencil_front), (false, &p.stencil_back)] {
                    let sd = MTLStencilDescriptor::new();
                    sd.setStencilFailureOperation(stencil_op(s[0]));
                    sd.setDepthFailureOperation(stencil_op(s[1]));
                    sd.setDepthStencilPassOperation(stencil_op(s[2]));
                    sd.setStencilCompareFunction(compare(s[3]));
                    sd.setReadMask(p.stencil_read_mask);
                    sd.setWriteMask(p.stencil_write_mask);
                    if front { dd.setFrontFaceStencil(Some(&sd)) } else { dd.setBackFaceStencil(Some(&sd)) }
                }
            }
            device.mtl.newDepthStencilStateWithDescriptor(&dd).map(Mtl)
        } else {
            None
        };

        Ok(Pipeline {
            state: Mtl(state),
            depth_stencil,
            cull: match p.cull_mode {
                2 => MTLCullMode::Front,
                3 => MTLCullMode::Back,
                _ => MTLCullMode::None,
            },
            front_ccw: p.front_ccw != 0,
            fill: if p.fill_mode == 2 { MTLTriangleFillMode::Lines } else { MTLTriangleFillMode::Fill },
            depth_bias: (p.depth_bias as f32, p.slope_scaled_depth_bias, p.depth_bias_clamp),
            depth_clip: p.depth_clip != 0,
            rootsig,
            needs_draw_params,
        })
    }
}

fn cstr(b: &[core::ffi::c_char]) -> &str {
    let bytes = unsafe { std::slice::from_raw_parts(b.as_ptr() as *const u8, b.len()) };
    let n = bytes.iter().position(|&c| c == 0).unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..n]).unwrap_or("")
}

/// A compute pipeline state (CS through MSC).
pub struct ComputePipeline {
    pub state: Mtl<ProtocolObject<dyn MTLComputePipelineState>>,
    pub tg_size: MTLSize,
    pub rootsig: Option<Arc<RootSig>>,
}

impl ComputePipeline {
    pub fn create(device: &Arc<Device>, p: &wire::m4dx_pipeline_create_compute_params, rootsig: Option<Arc<RootSig>>) -> Result<ComputePipeline, String> {
        let code: &[u8] = slice(p.cs, p.cs_size as u32);
        if code.is_empty() {
            return Err("no compute shader".into());
        }
        let cs = convert(device, code, rootsig.as_deref())?;
        let f = cs.lib.newFunctionWithName(&NSString::from_str(&cs.entry)).ok_or("compute entry point missing")?;
        let state = device.mtl.newComputePipelineStateWithFunction_error(&f).map_err(|e| format!("compute pipeline: {e:?}"))?;
        let [x, y, z] = cs.tg_size;
        Ok(ComputePipeline {
            state: Mtl(state),
            tg_size: MTLSize { width: x.max(1) as _, height: y.max(1) as _, depth: z.max(1) as _ },
            rootsig,
        })
    }
}
