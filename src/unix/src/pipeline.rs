// SPDX-License-Identifier: LGPL-3.0-or-later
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
    /// Static samplers: (byte offset of their table's slot in the top-level argument buffer, GPU
    /// address of the table). The table buffer and the sampler states stay alive with the root signature.
    pub static_table: Option<(u32, u64)>,
    _static_buffer: Option<crate::device::Buffer>,
    _static_samplers: Vec<crate::device::Sampler>,
}

/// MSC lays the top-level argument buffer out in root-parameter order: a descriptor table or a
/// root descriptor is one 8-byte GPU address (8-byte aligned), 32-bit constants are packed
/// 4-byte values. With static samplers, one more 8-byte slot follows all parameters: the GPU
/// address of a table of IRDescriptorTableEntry, one per static sampler in declaration order
/// (MSC UserManual, "Define a Global Root Signature"; found by the PC session from MSC's
/// reflection). Returns (parameter offsets, static-sampler slot offset, total size).
fn tlab_layout(params: &[wire::m4dx_root_param], static_samplers: bool) -> (Vec<u32>, Option<u32>, u32) {
    let mut off = 0u32;
    let mut offsets = Vec::with_capacity(params.len());
    for p in params {
        let (size, align) = if p.type_ == 1 { (4 * p.num_values, 4) } else { (8, 8) };
        off = off.next_multiple_of(align);
        offsets.push(off);
        off += size;
    }
    let mut slot = None;
    if static_samplers {
        off = off.next_multiple_of(8);
        slot = Some(off);
        off += 8;
    }
    (offsets, slot, off.next_multiple_of(8))
}

/// Creates the sampler states of a root signature's static samplers and the descriptor table MSC
/// reads them from: per sampler { gpuResourceID, 0, MipLODBias bits }.
fn static_sampler_table(device: &Arc<Device>, samplers: &[wire::m4dx_static_sampler]) -> Result<(crate::device::Buffer, Vec<crate::device::Sampler>), String> {
    let mut states = Vec::with_capacity(samplers.len());
    let mut table: Vec<u64> = Vec::with_capacity(samplers.len() * 3);
    for s in samplers {
        let mut p: wire::m4dx_sampler_create_params = unsafe { std::mem::zeroed() };
        p.filter = s.filter;
        p.address_u = s.address_u;
        p.address_v = s.address_v;
        p.address_w = s.address_w;
        p.mip_lod_bias = s.mip_lod_bias;
        p.max_anisotropy = s.max_anisotropy;
        p.comparison_func = s.comparison_func;
        // D3D12_STATIC_BORDER_COLOR: transparent black, opaque black, opaque white.
        p.border_color = match s.border_color {
            1 => [0.0, 0.0, 0.0, 1.0],
            2 => [1.0, 1.0, 1.0, 1.0],
            _ => [0.0; 4],
        };
        p.min_lod = s.min_lod;
        p.max_lod = s.max_lod;
        let st = crate::device::Sampler::create(device, &p).ok_or("static sampler state")?;
        table.extend_from_slice(&[st.mtl.gpuResourceID().to_raw(), 0, s.mip_lod_bias.to_bits() as u64]);
        states.push(st);
    }
    let bytes = table.len() as u64 * 8;
    let buf = crate::device::Buffer::create(device, bytes, wire::M4DX_HEAP_UPLOAD).ok_or("static sampler table")?;
    unsafe { std::ptr::copy_nonoverlapping(table.as_ptr() as *const u8, buf.cpu_ptr as *mut u8, bytes as usize) };
    Ok((buf, states))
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
        let (offsets, slot, tlab_size) = tlab_layout(params, !samplers.is_empty());
        let (mut static_table, mut buffer, mut states) = (None, None, Vec::new());
        if let Some(slot) = slot {
            let device = unsafe { crate::handles::device(p.device) }.ok_or("bad device handle")?;
            let (b, s) = static_sampler_table(&device, samplers)?;
            static_table = Some((slot, b.gpu_va));
            buffer = Some(b);
            states = s;
        }
        Ok(RootSig { ir, offsets, tlab_size, static_table, _static_buffer: buffer, _static_samplers: states })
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
    /// M4DX_SKIP_SHADERS names one of its shaders.
    pub skip: bool,
    /// DXGI formats of the colour targets (debug checks).
    pub rt_formats: [u32; 8],
    /// Raster sample count (render passes without attachments take it from the pipeline).
    pub sample_count: u32,
}

struct Stage {
    lib: Retained<ProtocolObject<dyn MTLLibrary>>,
    entry: String,
    reflection: serde_json::Value,
    tg_size: [u32; 3],
    hash: u64,
}

/// Debugging aid: M4DX_SKIP_SHADERS=hash,hash,... drops draws and dispatches using those shaders.
fn skipped(hash: u64) -> bool {
    static LIST: std::sync::OnceLock<Vec<u64>> = std::sync::OnceLock::new();
    LIST.get_or_init(|| {
        std::env::var("M4DX_SKIP_SHADERS").unwrap_or_default().split(',').filter_map(|h| u64::from_str_radix(h.trim(), 16).ok()).collect()
    })
    .contains(&hash)
}

/// FNV-1a of the application's shader bytecode: the name used by M4DX_SHADER_DUMP/REPLACE.
fn shader_hash(code: &[u8]) -> u64 {
    code.iter().fold(0xcbf29ce484222325u64, |h, b| (h ^ *b as u64).wrapping_mul(0x100000001b3))
}

fn convert(device: &Device, code: &[u8], rootsig: Option<&RootSig>, int_rt_mask: u8, dual_source: bool) -> Result<Stage, String> {
    // Debugging aids: M4DX_SHADER_DUMP=dir writes every shader as <hash>.bin; M4DX_SHADER_REPLACE=dir
    // uses <hash>.bin from there instead of the application's bytecode when it exists.
    let hash = shader_hash(code);
    if let Some(dir) = std::env::var_os("M4DX_SHADER_DUMP") {
        let _ = std::fs::write(std::path::Path::new(&dir).join(format!("{hash:016x}.bin")), code);
    }
    let replaced;
    let code = match std::env::var_os("M4DX_SHADER_REPLACE").and_then(|d| std::fs::read(std::path::Path::new(&d).join(format!("{hash:016x}.bin"))).ok()) {
        Some(r) => {
            eprintln!("m4dx: shader {hash:016x} replaced");
            replaced = r;
            &replaced[..]
        }
        None => code,
    };
    // SM 4/5 (FXC) bytecode goes through dxilconv first; MSC only takes DXIL.
    let converted;
    let code = if crate::dxilconv::is_dxbc_bytecode(code) {
        converted = crate::dxilconv::convert(code)?;
        &converted[..]
    } else {
        code
    };
    let c = msc::get()?.convert(code, rootsig.map(|r| &r.ir), int_rt_mask, dual_source)?;
    let data = dispatch2::DispatchData::from_bytes(&c.metallib);
    let lib = device.mtl.newLibraryWithData_error(&data).map_err(|e| format!("newLibraryWithData: {e:?}"))?;
    if std::env::var_os("M4DX_DUMP_REFLECTION").is_some() {
        eprintln!("m4dx: reflection {hash:016x} {}: {}", c.entry_point, c.reflection_json);
    }
    let reflection = serde_json::from_str(&c.reflection_json).unwrap_or(serde_json::Value::Null);
    Ok(Stage { lib, entry: c.entry_point, reflection, tg_size: c.tg_size, hash })
}

fn vertex_format(dxgi: u32) -> Option<MTLVertexFormat> {
    use MTLVertexFormat as V;
    Some(match dxgi {
        2 => V::Float4,              // R32G32B32A32_FLOAT
        3 => V::UInt4,
        4 => V::Int4,
        6 => V::Float3,              // R32G32B32_FLOAT
        7 => V::UInt3,
        8 => V::Int3,
        10 => V::Half4,              // R16G16B16A16_FLOAT
        11 => V::UShort4Normalized,
        12 => V::UShort4,            // R16G16B16A16_UINT
        13 => V::Short4Normalized,
        14 => V::Short4,
        16 => V::Float2,             // R32G32_FLOAT
        17 => V::UInt2,
        18 => V::Int2,
        24 => V::UInt1010102Normalized, // R10G10B10A2_UNORM
        26 => V::FloatRG11B10,       // R11G11B10_FLOAT
        28 => V::UChar4Normalized,   // R8G8B8A8_UNORM
        30 => V::UChar4,             // R8G8B8A8_UINT
        31 => V::Char4Normalized,    // R8G8B8A8_SNORM
        32 => V::Char4,
        34 => V::Half2,              // R16G16_FLOAT
        35 => V::UShort2Normalized,
        36 => V::UShort2,
        37 => V::Short2Normalized,
        38 => V::Short2,
        41 => V::Float,              // R32_FLOAT
        42 => V::UInt,               // R32_UINT
        43 => V::Int,
        49 => V::UChar2Normalized,   // R8G8_UNORM
        50 => V::UChar2,
        51 => V::Char2Normalized,
        52 => V::Char2,
        54 => V::Half,               // R16_FLOAT
        56 => V::UShortNormalized,
        57 => V::UShort,
        58 => V::ShortNormalized,
        59 => V::Short,
        61 => V::UCharNormalized,    // R8_UNORM
        62 => V::UChar,
        63 => V::CharNormalized,
        64 => V::Char,
        87 | 88 => V::UChar4Normalized_BGRA, // B8G8R8A8_UNORM / B8G8R8X8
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
        let vs = convert(device, vs_code, rootsig.as_deref(), 0, false)?;
        let int_rt_mask = (0..(p.rt_count as usize).min(8))
            .filter(|&i| mtl_format(p.rt_formats[i]).is_some_and(|f| crate::formats::component_kind(f) != 'f'))
            .fold(0u8, |m, i| m | 1 << i);
        let dual_source = p.blend[0].enable != 0 && [p.blend[0].src, p.blend[0].dst, p.blend[0].src_alpha, p.blend[0].dst_alpha].iter().any(|f| (16..=19).contains(f));
        let ps = if ps_code.is_empty() { None } else { Some(convert(device, ps_code, rootsig.as_deref(), int_rt_mask, dual_source)?) };
        let skip = skipped(vs.hash) || ps.as_ref().is_some_and(|p| skipped(p.hash));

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

        // Reject what Metal would assert on (D3D12 fails these PSOs with E_INVALIDARG too).
        let rts = (p.rt_count as usize).min(8);
        let renderable = |i: usize| mtl_format(p.rt_formats[i]).filter(|f| crate::formats::block_info(*f).is_none());
        let src1 = |b: &wire::m4dx_blend_rt| b.enable != 0 && [b.src, b.dst, b.src_alpha, b.dst_alpha].iter().any(|f| (16..=19).contains(f));
        // Dual-source blending: only RT 0 may be written. RT formats the PS doesn't write are allowed
        // (and dropped from the Metal pipeline); blending SRC1 into an RT other than 0 is not.
        let ps_rts = ps.as_ref().and_then(|p| p.reflection["state"]["num_render_targets"].as_u64()).unwrap_or(8) as usize;
        let dual = src1(&p.blend[0]);
        if dual && (1..rts.min(ps_rts)).any(|i| renderable(i).is_some()) {
            return Err("dual-source blending with more than one render target".into());
        }
        // Only RTs the pixel shader writes count (D3D12 accepts blending on an integer RT the PS doesn't write).
        for i in 0..rts.min(ps_rts) {
            if p.blend[i].enable != 0 && renderable(i).is_some_and(|f| crate::formats::component_kind(f) != 'f') {
                return Err(format!("blending enabled on integer render target {i}"));
            }
        }
        for i in 0..rts {
            // Formats that can't be render targets (block-compressed) are accepted by D3D12 and ignored.
            let Some(fmt) = renderable(i) else { continue };
            if dual && i > 0 {
                continue;
            }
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
        // Depth-aware mapping (typeless R32 -> Depth32Float...); a non-depth DSVFormat is ignored.
        let depth_fmt = crate::formats::texture_format(p.dsv_format, true).filter(|f| crate::formats::is_depth(*f));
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
            skip,
            rt_formats: std::array::from_fn(|i| if i < p.rt_count as usize { p.rt_formats[i] } else { 0 }),
            sample_count: p.sample_count.max(1),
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
    pub hash: u64,
    pub skip: bool,
}

impl ComputePipeline {
    pub fn create(device: &Arc<Device>, p: &wire::m4dx_pipeline_create_compute_params, rootsig: Option<Arc<RootSig>>) -> Result<ComputePipeline, String> {
        let code: &[u8] = slice(p.cs, p.cs_size as u32);
        if code.is_empty() {
            return Err("no compute shader".into());
        }
        let cs = convert(device, code, rootsig.as_deref(), 0, false)?;
        let f = cs.lib.newFunctionWithName(&NSString::from_str(&cs.entry)).ok_or("compute entry point missing")?;
        let state = device.mtl.newComputePipelineStateWithFunction_error(&f).map_err(|e| format!("compute pipeline: {e:?}"))?;
        let [x, y, z] = cs.tg_size;
        Ok(ComputePipeline {
            state: Mtl(state),
            tg_size: MTLSize { width: x.max(1) as _, height: y.max(1) as _, depth: z.max(1) as _ },
            rootsig,
            hash: cs.hash,
            skip: skipped(cs.hash),
        })
    }
}
