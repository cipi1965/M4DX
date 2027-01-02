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
    /// What it was created from (stream output derives root signatures with extra root UAVs).
    src: RootSigSource,
}

impl RootSig {
    /// The device of its static-sampler table, if it has one: the only GPU memory a root signature owns.
    pub fn device(&self) -> Option<Arc<Device>> {
        self._static_buffer.as_ref().map(|b| b.device.clone())
    }

    /// Descriptor-table parameter `param`: the indices (from the table's start) of its CBV descriptors, at most
    /// `max` of them; empty for any other parameter type (stereo near scan).
    pub fn table_cbvs(&self, param: usize, max: usize) -> Vec<u32> {
        let mut out = Vec::new();
        let Some(p) = self.src.params.get(param).filter(|p| p.type_ == 0) else { return out };
        let mut next = 0u32;
        for r in self.src.ranges.iter().skip(p.first_range as usize).take(p.range_count as usize) {
            let start = if r.offset == u32::MAX { next } else { r.offset };
            if r.type_ == 2 {
                let n = if r.count == u32::MAX { 1 } else { r.count };
                out.extend((start..start.saturating_add(n)).take(max - out.len()));
                if out.len() >= max {
                    break;
                }
            }
            if r.count == u32::MAX {
                break;
            }
            next = start.saturating_add(r.count);
        }
        out
    }

    /// Root descriptors as [DXIL resource class (0 SRV, 1 UAV, 2 CBV), space, register], for the
    /// DXIL rewrites (`dxilconv::rewrite`).
    pub fn root_descriptors(&self) -> Vec<[u32; 3]> {
        self.src
            .params
            .iter()
            .filter_map(|p| match p.type_ {
                2 => Some([2, p.space, p.shader_register]),
                3 => Some([0, p.space, p.shader_register]),
                4 => Some([1, p.space, p.shader_register]),
                _ => None,
            })
            // Static samplers as [3 (Sampler), space, register]: the custom-border rewrite leaves them alone.
            .chain(self.src.samplers.iter().map(|s| [3, s.space, s.shader_register]))
            .collect()
    }

    /// M4DX_UAV_RESOURCE: where UAV register `reg` of `space` lives in the root arguments, as seen by a
    /// stage with D3D12_SHADER_VISIBILITY `vis` (None: a compute shader, which sees every parameter).
    fn uav_slot(&self, space: u32, reg: u32, vis: Option<u32>, srv: bool) -> Option<crate::uavres::UavSlot> {
        // Root parameter type and descriptor range type: UAV 4 / 1, SRV 3 / 0.
        let (root_type, range_type) = if srv { (3, 0) } else { (4, 1) };
        use crate::uavres::UavSlot;
        let seen = |p: &wire::m4dx_root_param| vis.is_none_or(|v| p.visibility == 0 || p.visibility == v);
        for (i, p) in self.src.params.iter().enumerate() {
            if p.type_ == root_type && p.space == space && p.shader_register == reg && seen(p) {
                return Some(UavSlot::Root(*self.offsets.get(i)?));
            }
        }
        for (i, p) in self.src.params.iter().enumerate() {
            if p.type_ != 0 || !seen(p) {
                continue;
            }
            // Descriptor offsets from the table start; OFFSET_APPEND (0xffffffff) follows the previous range.
            let mut next = Some(0u32);
            for r in self.src.ranges.iter().skip(p.first_range as usize).take(p.range_count as usize) {
                let start = if r.offset == u32::MAX { next } else { Some(r.offset) };
                if r.type_ == range_type && r.space == space && reg >= r.base_register && (r.count == u32::MAX || reg - r.base_register < r.count) {
                    return Some(UavSlot::Table(*self.offsets.get(i)?, start?.checked_add(reg - r.base_register)?));
                }
                next = if r.count == u32::MAX { None } else { start.and_then(|s| s.checked_add(r.count)) };
            }
        }
        None
    }

    /// M4DX_UAV_RESOURCE: the UAVs a group of shader stages `(code, visibility)` may access, resolved
    /// against this root signature where it can be (crate::uavres). `extra`: the group also writes
    /// UAVs M4DX adds (stream output): any.
    pub fn uav_use(rs: Option<&RootSig>, stages: &[(&[u8], Option<u32>)], extra: bool) -> crate::uavres::UavUse {
        RootSig::binding_use(rs, stages, extra, false)
    }

    /// `uav_use` for SRVs (M4DX_UAV_RESOURCE's passlog diagnostics only): `writes` stays false.
    pub fn srv_use(rs: Option<&RootSig>, stages: &[(&[u8], Option<u32>)]) -> crate::uavres::UavUse {
        RootSig::binding_use(rs, stages, false, true)
    }

    fn binding_use(rs: Option<&RootSig>, stages: &[(&[u8], Option<u32>)], extra: bool, srv: bool) -> crate::uavres::UavUse {
        use crate::sig::Class;
        let class = if srv { Class::Srv } else { Class::Uav };
        let mut u = crate::uavres::UavUse { access: extra, writes: extra, any: extra, sig_hash: rs.map_or(0, |r| r.ir.1), ..Default::default() };
        if !crate::uavres::enabled() {
            // Unused: everything counts as any.
            u.access = stages.iter().any(|(c, _)| crate::sig::accesses_uavs(c)) || extra;
            u.any = true;
            return u;
        }
        for &(code, vis) in stages {
            let accesses = if srv { crate::sig::bindings(code).is_none_or(|b| b.iter().any(|b| b.class == Class::Srv)) && !code.is_empty() } else { crate::sig::accesses_uavs(code) };
            if !accesses {
                continue;
            }
            u.access = true;
            u.writes |= !srv && crate::sig::writes_uavs(code);
            if u.any {
                continue;
            }
            let (Some(rs), Some(bindings)) = (rs, crate::sig::class_bindings(code, class)) else {
                u.any = true;
                continue;
            };
            for b in bindings {
                if b.upper == u32::MAX || (b.upper - b.lower) as usize >= crate::uavres::MAX_SLOTS || u.slots.len() > crate::uavres::MAX_SLOTS {
                    u.any = true;
                    break;
                }
                for reg in b.lower..=b.upper {
                    match rs.uav_slot(b.space, reg, vis, srv) {
                        Some(s) if !u.slots.contains(&s) => u.slots.push(s),
                        Some(_) => {}
                        None => u.any = true,
                    }
                }
            }
        }
        if u.any {
            u.slots.clear();
        }
        u
    }

    /// M4DX_RR_NARROW: the resources a group of shader stages `(code, visibility)` may read through SRVs
    /// or UAVs (what Pipeline::geo_reads covers), resolved against this root signature where it can be
    /// (crate::uavres). SM 4/5 bytecode: its RDEF bindings, or with `decl` (M4DX_DXBC_BINDINGS) its declarations
    /// when RDEF is stripped. Off: unused (any).
    pub fn srv_uav_use(rs: Option<&RootSig>, stages: &[(&[u8], Option<u32>)], decl: bool) -> crate::uavres::UavUse {
        use crate::sig::Class;
        let mut u = crate::uavres::UavUse { sig_hash: rs.map_or(0, |r| r.ir.1), ..Default::default() };
        if !crate::uavres::rr_narrow() {
            u.access = true;
            u.any = true;
            return u;
        }
        for &(code, vis) in stages {
            if code.is_empty() {
                continue;
            }
            for (class, srv) in [(Class::Srv, true), (Class::Uav, false)] {
                // None: the shader indexes the resource heap, or its bindings are unknown (no PSV0 or RDEF, and
                // no readable declarations with `decl`).
                let bindings = crate::sig::class_bindings_rdef_decl(code, class, decl);
                if bindings.as_ref().is_some_and(|b| b.is_empty()) {
                    continue;
                }
                u.access = true;
                if u.any {
                    continue;
                }
                let (Some(rs), Some(bindings)) = (rs, bindings) else {
                    u.any = true;
                    continue;
                };
                for b in bindings {
                    if b.upper == u32::MAX || (b.upper - b.lower) as usize >= crate::uavres::MAX_SLOTS || u.slots.len() > crate::uavres::MAX_SLOTS {
                        u.any = true;
                        break;
                    }
                    for reg in b.lower..=b.upper {
                        match rs.uav_slot(b.space, reg, vis, srv) {
                            Some(s) if !u.slots.contains(&s) => u.slots.push(s),
                            Some(_) => {}
                            None => u.any = true,
                        }
                    }
                }
            }
        }
        if u.any {
            u.slots.clear();
        }
        u
    }

    /// Parameter `i` as (D3D12_ROOT_PARAMETER_TYPE, value count for constants), to tell whether a
    /// root argument can carry over to another root signature.
    pub fn param_kind(&self, i: usize) -> Option<(u32, u32)> {
        self.src.params.get(i).map(|p| (p.type_, if p.type_ == 1 { p.num_values } else { 0 }))
    }

    /// Bytes parameter `i` occupies in the top-level argument buffer.
    pub fn param_size(&self, i: usize) -> usize {
        match self.param_kind(i) {
            Some((1, n)) => n as usize * 4,
            Some(_) => 8,
            None => 0,
        }
    }
}

#[derive(Clone)]
struct RootSigSource {
    device: u64,
    params: Vec<wire::m4dx_root_param>,
    ranges: Vec<wire::m4dx_root_range>,
    samplers: Vec<wire::m4dx_static_sampler>,
    flags: u32,
}

impl RootSigSource {
    /// M4DX_MSC_DUMP failures.csv: the root signature as `;`-separated entries, no commas.
    /// Table `T<visibility>[<class><base>+<count> s<space> @<offset>|...]`, root constants
    /// `K b<reg> s<space> n<values>`, root descriptors `<class><reg> s<space>`, static samplers
    /// `S s<reg> s<space>`. count/offset -1 = unbounded/append.
    fn describe(&self) -> String {
        let n = |v: u32| if v == u32::MAX { "-1".to_string() } else { v.to_string() };
        let mut out: Vec<String> = Vec::new();
        for p in &self.params {
            out.push(match p.type_ {
                0 => {
                    let r: Vec<String> = self
                        .ranges
                        .iter()
                        .skip(p.first_range as usize)
                        .take(p.range_count as usize)
                        .map(|r| format!("{}{}+{} s{} @{} f{:x}", ["t", "u", "b", "s"].get(r.type_ as usize).unwrap_or(&"?"), r.base_register, n(r.count), r.space, n(r.offset), r.flags))
                        .collect();
                    format!("T{}[{}]", p.visibility, r.join("|"))
                }
                1 => format!("K b{} s{} n{}", p.shader_register, p.space, p.num_values),
                t => format!("{}{} s{} v{}", ["", "", "b", "t", "u"].get(t as usize).unwrap_or(&"?"), p.shader_register, p.space, p.visibility),
            });
        }
        for s in &self.samplers {
            out.push(format!("S s{} s{}", s.shader_register, s.space));
        }
        out.join(";")
    }

    /// D3D12 fails a PSO whose shader binds a sized array the root signature doesn't hold in one
    /// range, root descriptor or static sampler, even when neighbouring ranges cover the rest
    /// (vkd3d-proton test_descriptor_range_validation, test_static_sampler_dynamic_index).
    /// Unsized arrays aren't checked (D3D12 doesn't either), nor bindings the root signature
    /// doesn't cover at all.
    fn check_bindings(&self, code: &[u8]) -> Result<(), String> {
        use crate::sig::Class;
        let Some(bindings) = crate::sig::bindings(code) else { return Ok(()) };
        // (class, space, first, last) of everything the root signature holds.
        let mut held: Vec<(Class, u32, u32, u32)> = Vec::new();
        for p in &self.params {
            let single = |c| (c, p.space, p.shader_register, p.shader_register);
            match p.type_ {
                0 => {
                    for r in self.ranges.iter().skip(p.first_range as usize).take(p.range_count as usize) {
                        let class = match r.type_ {
                            0 => Class::Srv,
                            1 => Class::Uav,
                            2 => Class::Cbv,
                            _ => Class::Sampler,
                        };
                        let last = if r.count == u32::MAX { u32::MAX } else { r.base_register.saturating_add(r.count.max(1) - 1) };
                        held.push((class, r.space, r.base_register, last));
                    }
                }
                1 | 2 => held.push(single(Class::Cbv)),
                3 => held.push(single(Class::Srv)),
                4 => held.push(single(Class::Uav)),
                _ => {}
            }
        }
        for s in &self.samplers {
            held.push((Class::Sampler, s.space, s.shader_register, s.shader_register));
        }
        for b in bindings.iter().filter(|b| b.upper != u32::MAX && b.upper > b.lower) {
            let same = |h: &&(Class, u32, u32, u32)| h.0 == b.class && h.1 == b.space;
            let starts = held.iter().filter(same).any(|h| h.2 <= b.lower && b.lower <= h.3);
            let whole = held.iter().filter(same).any(|h| h.2 <= b.lower && b.upper <= h.3);
            if starts && !whole {
                return Err(format!("{:?} registers {}..={} (space {}) span several root signature entries", b.class, b.lower, b.upper, b.space));
            }
        }
        Ok(())
    }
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

/// Table offset of the opaque-white twin of a sampler-heap entry, and of its border-colour raw SRV
/// (M4DX's shader-visible sampler heaps hold 2048 entries, then these two shadow regions:
/// d3d12_main.cpp, DescriptorHeap).
pub const BORDER_WHITE_OFFSET: u32 = 2048;
pub const BORDER_COLOUR_OFFSET: u32 = 4096;

/// The hidden ranges of the custom-border-colour rewrite (dxilconv::rw::CUSTOM_BORDER), in
/// register space + BORDER_SPACE of the table's own ranges: a sampler range gets a sampler range
/// at +BORDER_WHITE_OFFSET and a raw-SRV range at +BORDER_COLOUR_OFFSET; an SRV range gets a CBV
/// range at the same entries (the texture descriptor's gpuVA points at its swizzle record). MSC
/// 4.0b3 accepts mixed tables and does not bound table indices (checked with a native harness).
fn border_ranges(r: &[wire::m4dx_root_range], v: &mut Vec<IRDescriptorRange1>) {
    let space = crate::dxilconv::rw::BORDER_SPACE;
    let mut next = 0u32; // resolves D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND
    for d in r {
        let off = if d.offset == u32::MAX { next } else { d.offset };
        next = if d.count == u32::MAX { u32::MAX } else { off.saturating_add(d.count) };
        if d.space >= space {
            continue;
        }
        let mut add = |ty, offset| {
            v.push(IRDescriptorRange1 {
                RangeType: ty,
                NumDescriptors: msc::range_count(d.base_register, d.count),
                BaseShaderRegister: d.base_register,
                RegisterSpace: d.space + space,
                Flags: d.flags as _,
                OffsetInDescriptorsFromTableStart: offset,
            })
        };
        match d.type_ {
            3 => {
                add(IRDescriptorRangeTypeSampler, off.saturating_add(BORDER_WHITE_OFFSET));
                add(IRDescriptorRangeTypeSRV, off.saturating_add(BORDER_COLOUR_OFFSET));
            }
            0 => add(IRDescriptorRangeTypeCBV, off),
            _ => {}
        }
    }
}

/// The ranges Texture2DArray resources move to (dxilconv::rw::ARRAY_TWINS): every SRV and UAV range again, in register space +
/// ARRAY_SPACE, over the array half of the descriptor heap.
fn array_ranges(r: &[wire::m4dx_root_range], v: &mut Vec<IRDescriptorRange1>) {
    use crate::dxilconv::rw::{ARRAY_SPACE, ARRAY_TWIN_OFFSET};
    let mut next = 0u32; // resolves D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND
    for d in r {
        let off = if d.offset == u32::MAX { next } else { d.offset };
        next = if d.count == u32::MAX { u32::MAX } else { off.saturating_add(d.count) };
        if d.type_ <= 1 && d.space < ARRAY_SPACE {
            v.push(IRDescriptorRange1 {
                RangeType: d.type_ as _,
                NumDescriptors: msc::range_count(d.base_register, d.count),
                BaseShaderRegister: d.base_register,
                RegisterSpace: d.space + ARRAY_SPACE,
                Flags: d.flags as _,
                OffsetInDescriptorsFromTableStart: off.saturating_add(ARRAY_TWIN_OFFSET),
            });
        }
    }
}

#[test]
fn array_ranges_follow_the_tables() {
    let r = |type_, base_register, count, offset| wire::m4dx_root_range { type_, count, base_register, space: 2, flags: 0, offset };
    let mut v = Vec::new();
    // SRV t0-t3, CBV b0, UAV u1 (appended), SRV t7 at 20.
    array_ranges(&[r(0, 0, 4, u32::MAX), r(2, 0, 1, u32::MAX), r(1, 1, 1, u32::MAX), r(0, 7, 1, 20)], &mut v);
    let got: Vec<_> = v.iter().map(|q| (q.RangeType as u32, q.BaseShaderRegister, q.RegisterSpace, q.OffsetInDescriptorsFromTableStart - (1 << 20))).collect();
    assert_eq!(got, [(0, 0, 0x1000_0002, 0), (1, 1, 0x1000_0002, 5), (0, 7, 0x1000_0002, 20)]);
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
        let border = crate::dxilconv::rewrite_flags() & crate::dxilconv::rw::CUSTOM_BORDER != 0;
        let arrays = crate::dxilconv::rewrite_flags() & crate::dxilconv::rw::ARRAY_TWINS != 0;
        for rp in params {
            let mut v = Vec::new();
            if rp.type_ == 0 {
                let r = ranges.get(rp.first_range as usize..(rp.first_range + rp.range_count) as usize).ok_or("bad range index")?;
                for d in r {
                    v.push(IRDescriptorRange1 {
                        RangeType: d.type_ as _,
                        NumDescriptors: msc::range_count(d.base_register, d.count),
                        BaseShaderRegister: d.base_register,
                        RegisterSpace: d.space,
                        Flags: d.flags as _,
                        OffsetInDescriptorsFromTableStart: d.offset,
                    });
                }
                if border {
                    border_ranges(r, &mut v);
                }
                if arrays {
                    array_ranges(r, &mut v);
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
        let hash = {
            fn raw<T>(v: &[T]) -> &[u8] {
                unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, std::mem::size_of_val(v)) }
            }
            let mut h = crate::shader_cache::Fnv128::new();
            h.field(raw(params)).field(raw(ranges)).field(raw(samplers)).field(&p.flags.to_le_bytes());
            if border {
                h.field(b"m4dx-border-ranges-1");
            }
            if arrays {
                h.field(b"m4dx-array-ranges-1");
            }
            h.finish() as u64
        };
        let ir = msc::get()?.root_signature(&desc, hash)?;
        let (offsets, slot, tlab_size) = tlab_layout(params, !samplers.is_empty());
        let (mut static_table, mut buffer, mut states) = (None, None, Vec::new());
        if let Some(slot) = slot {
            let device = unsafe { crate::handles::device(p.device) }.ok_or("bad device handle")?;
            let (b, s) = static_sampler_table(&device, samplers)?;
            static_table = Some((slot, b.gpu_va));
            buffer = Some(b);
            states = s;
        }
        let src = RootSigSource { device: p.device, params: params.to_vec(), ranges: ranges.to_vec(), samplers: samplers.to_vec(), flags: p.flags };
        Ok(RootSig { ir, offsets, tlab_size, static_table, _static_buffer: buffer, _static_samplers: states, src })
    }
}

impl RootSig {
    /// Number of the application's root parameters.
    pub fn param_count(&self) -> usize {
        self.src.params.len()
    }

    /// This root signature plus `count` root UAVs u0.. in register `space`, visible to all stages
    /// (stream output's generated GS). Geometry-shader root access is allowed.
    pub fn with_root_uavs(&self, count: u32, space: u32) -> Result<RootSig, String> {
        let mut params = self.src.params.clone();
        for r in 0..count {
            let mut q: wire::m4dx_root_param = unsafe { std::mem::zeroed() };
            q.type_ = 4; // D3D12_ROOT_PARAMETER_TYPE_UAV
            q.visibility = 0;
            q.shader_register = r;
            q.space = space;
            params.push(q);
        }
        let mut p: wire::m4dx_rootsig_create_params = unsafe { std::mem::zeroed() };
        p.device = self.src.device;
        p.params = params.as_ptr() as u64;
        p.param_count = params.len() as u32;
        p.ranges = self.src.ranges.as_ptr() as u64;
        p.range_count = self.src.ranges.len() as u32;
        p.samplers = self.src.samplers.as_ptr() as u64;
        p.sampler_count = self.src.samplers.len() as u32;
        p.flags = self.src.flags & !0x20; // DENY_GEOMETRY_SHADER_ROOT_ACCESS
        RootSig::create(&p)
    }
}

/// The bytes of plain wire structs (pipeline cache keys).
fn raw<T: Copy>(v: &[T]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, std::mem::size_of_val(v)) }
}

fn slice<'a, T>(ptr: u64, n: u32) -> &'a [T] {
    if ptr == 0 || n == 0 { &[] } else { unsafe { std::slice::from_raw_parts(ptr as *const T, n as usize) } }
}

pub struct Pipeline {
    /// Its release waits for the GPU there (Device::release_after_gpu).
    pub device: Arc<Device>,
    /// Ready at creation, or still compiling with M4DX_PSO_DEFER (pso_defer.rs; `get` waits).
    pub state: crate::pso_defer::Lazy<ProtocolObject<dyn MTLRenderPipelineState>>,
    /// Depth-stencil state, indexed by the bound DSV's read-only flags (bit 0 depth, bit 1
    /// stencil): a read-only DSV turns the pipeline's writes off.
    pub depth_stencil: [Option<Mtl<ProtocolObject<dyn MTLDepthStencilState>>>; 4],
    pub cull: MTLCullMode,
    pub front_ccw: bool,
    pub fill: MTLTriangleFillMode,
    pub depth_bias: (f32, f32, f32),
    pub depth_clip: bool,
    pub rootsig: Option<Arc<RootSig>>,
    pub needs_draw_params: bool,
    /// Vertex-buffer slots its input layout fetches from (bit per slot; 0 for emulated pipelines).
    pub vb_slots: u32,
    /// M4DX_SKIP_SHADERS names one of its shaders.
    pub skip: bool,
    /// DXGI formats of the colour targets (debug checks).
    pub rt_formats: [u32; 8],
    /// Raster sample count (render passes without attachments take it from the pipeline).
    pub sample_count: u32,
    /// GS/HS/DS through MSC's emulation: a mesh pipeline, drawn with gsemu.
    pub emu: Option<Emu>,
    /// Stream output, and the application root signature's parameter count: `rootsig` is then the
    /// derived one (application parameters, then so::EXTRA_UAVS root UAVs).
    pub so: Option<(crate::so::SoState, usize)>,
    /// Pipelines created with DSVFormat UNKNOWN but depth or stencil testing on: D3D12 tests
    /// against whatever DSV is bound at draw time; Metal bakes the depth format into the pipeline.
    pub depth_variants: Option<Box<DepthVariants>>,
    /// D3D12_INDEX_BUFFER_STRIP_CUT_VALUE (0 disabled, 1 0xFFFF, 2 0xFFFFFFFF). Metal always cuts
    /// strips at the all-ones value of the index type; queue.rs rewrites the indices when they differ.
    pub strip_cut: u32,
    /// Its vertex-side stages (VS, HS, DS, GS, or their emulation) may access SRVs or UAVs
    /// (sig::reads_resources): draws with it take the geometry-stage waits that
    /// narrow barrier stages defer (default; queue.rs Sync).
    pub geo_reads: bool,
    /// Some stage may write UAVs (sig::writes_uavs; stream output too). M4DX_ENCODE_ASYNC=queue keeps a
    /// render pass open across a list boundary only while no draw in it could have written memory other
    /// than its attachments (queue.rs `Carry`).
    pub writes_uavs: bool,
    /// Its vertex-side stages may write UAVs.
    pub geo_writes_uavs: bool,
    /// Its vertex-side stages (`geo_uav_access`) or any stage (`uav_access`) bind UAVs or index the
    /// resource heap, so they may read or write UAVs (sig::accesses_uavs; stream output too). The
    /// stages a UAV barrier waits for with M4DX_UAV_TRACK=1 (queue.rs Sync::uav_access).
    pub geo_uav_access: bool,
    pub uav_access: bool,
    /// FNV-1a of the VS and PS bytecode (the M4DX_SHADER_DUMP names), for M4DX_PASSLOG and the memory history (faultlog.rs; 0 with both off).
    pub shader_hashes: [u64; 2],
    /// M4DX_RR_NARROW: the resources its vertex-side stages may read through SRVs or UAVs.
    pub rr_geo: crate::uavres::UavUse,
    /// M4DX_RT_COMPRESS: the resources its pixel shader may read (feedback check, queue.rs
    /// `rtc_feedback`); unused (default) when the flag is off.
    pub rtc_ps: crate::uavres::UavUse,
}

/// The descriptor a pipeline was created from, kept to make variants for other depth formats.
enum VariantDesc {
    Render(Retained<MTLRenderPipelineDescriptor>),
    Mesh(Retained<MTLMeshRenderPipelineDescriptor>),
}

type VariantCache = (VariantDesc, Vec<(MTLPixelFormat, Option<Mtl<ProtocolObject<dyn MTLRenderPipelineState>>>)>);

/// Lazily created variants of a pipeline for the depth format of the bound DSV.
pub struct DepthVariants {
    /// Depth-stencil states (indexed like Pipeline::depth_stencil) for draws with a DSV bound.
    pub depth_stencil: [Option<Mtl<ProtocolObject<dyn MTLDepthStencilState>>>; 4],
    cache: std::sync::Mutex<VariantCache>,
    /// M4DX_PSO_CACHE key of the base pipeline (variants add the depth format).
    key: Option<u128>,
}
// The descriptor is only touched under the mutex.
unsafe impl Send for DepthVariants {}
unsafe impl Sync for DepthVariants {}

impl DepthVariants {
    /// The pipeline for depth attachment format `f`, created on first use. None if Metal
    /// rejects it (the draw then uses the pipeline without a depth format).
    pub fn state(&self, device: &Device, f: MTLPixelFormat) -> Option<Retained<ProtocolObject<dyn MTLRenderPipelineState>>> {
        let mut g = self.cache.lock().unwrap();
        if let Some((_, s)) = g.1.iter().find(|(k, _)| *k == f) {
            return s.as_ref().map(|s| s.0.clone());
        }
        let stencil = if has_stencil(f) { f } else { MTLPixelFormat::Invalid };
        let key = self.key.map(|k| crate::shader_cache::Fnv128(k).field(b"depth").field(&(f.0 as u64).to_le_bytes()).finish());
        let r = crate::stats::timed(crate::stats::PSO_VARIANT, || match &g.0 {
            VariantDesc::Render(d) => {
                d.setDepthAttachmentPixelFormat(f);
                d.setStencilAttachmentPixelFormat(stencil);
                crate::pso_cache::render(&device.mtl, crate::pso_cache::RenderDesc::Render(d), key).map_err(|e| format!("{e:?}"))
            }
            VariantDesc::Mesh(d) => {
                d.setDepthAttachmentPixelFormat(f);
                d.setStencilAttachmentPixelFormat(stencil);
                crate::pso_cache::render(&device.mtl, crate::pso_cache::RenderDesc::Mesh(d), key).map_err(|e| format!("{e:?}"))
            }
        });
        let s = match r {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("m4dx: pipeline variant for depth format {f:?}: {e}");
                None
            }
        };
        if crate::env_flags::trace() {
            eprintln!("m4dx: pipeline variant for depth format {f:?} (PSO DSVFormat UNKNOWN)");
        }
        g.1.push((f, s.clone().map(Mtl)));
        s
    }
}

struct Stage {
    lib: Retained<ProtocolObject<dyn MTLLibrary>>,
    entry: String,
    /// M4DX_PSO_CACHE: identity of the converted code (metallib, entry point, stage-in), 0 when off.
    id: u128,
    reflection: serde_json::Value,
    tg_size: [u32; 3],
    hash: u64,
    /// M4DX_MSC_DUMP: the conversion variant (msc_dump::variant), 0 when off.
    variant: u64,
    /// Emulation: the synthesized stage-in function's library (vertex shaders).
    stage_in: Option<Retained<ProtocolObject<dyn MTLLibrary>>>,
    vs_output_size: u32,
    gs: Option<msc::GsInfo>,
    hs: Option<msc::HsInfo>,
    ds: Option<msc::DsInfo>,
}

// MTLLibrary is thread-safe; the rest is plain data. Shared through the M4DX_PSO_STAGES memo.
unsafe impl Send for Stage {}
unsafe impl Sync for Stage {}

/// M4DX_PSO_STAGES=<entries> (`1`: 4096; off by default): converted shaders (MTLLibrary, reflection)
/// kept in memory under the shader cache's pre-rewrite key, so PSOs sharing a shader (HZD: 48,800
/// lookups for ~16.5k shaders) skip the cache read, `newLibraryWithData` and the reflection parse, and
/// concurrent creations of one shader convert it once (the others wait for it). Oldest entries go first.
fn stage_memo_cap() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| match std::env::var("M4DX_PSO_STAGES").ok().and_then(|v| v.trim().parse::<usize>().ok()) {
        Some(1) => 4096,
        Some(n) => n,
        None => 0,
    })
}

type StageSlot = Arc<std::sync::Mutex<Option<Arc<Stage>>>>;
struct StageMemo {
    map: std::collections::HashMap<u128, StageSlot>,
    order: std::collections::VecDeque<u128>,
}

/// The memo's slot for `key` (created empty): its lock is held while the shader is converted.
fn stage_slot(key: u128) -> StageSlot {
    static M: std::sync::OnceLock<std::sync::Mutex<StageMemo>> = std::sync::OnceLock::new();
    let mut m = M.get_or_init(|| std::sync::Mutex::new(StageMemo { map: Default::default(), order: Default::default() })).lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = m.map.get(&key) {
        return s.clone();
    }
    while m.order.len() >= stage_memo_cap() {
        let Some(old) = m.order.pop_front() else { break };
        m.map.remove(&old);
    }
    let s: StageSlot = Default::default();
    m.map.insert(key, s.clone());
    m.order.push_back(key);
    s
}

/// How draws with an emulated (mesh) pipeline are encoded (gsemu.rs).
#[derive(Clone, Copy, Debug)]
pub enum Emu {
    Geometry(crate::gsemu::GeometryConfig),
    Tessellation(crate::gsemu::TessellationConfig),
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

/// The stages of a graphics pipeline by the names M4DX_SHADER_DUMP gives them, for its error line.
pub fn stage_names(p: &wire::m4dx_pipeline_create_graphics_params) -> String {
    [("vs", p.vs, p.vs_size as u32), ("hs", p.hs, p.hs_size as u32), ("ds", p.ds, p.ds_size as u32), ("gs", p.gs, p.gs_size as u32), ("ps", p.ps, p.ps_size as u32)]
        .into_iter()
        .filter(|s| s.1 != 0 && s.2 != 0)
        .map(|(n, code, size)| format!("{n} {:016x}", shader_hash(slice(code, size))))
        .collect::<Vec<_>>()
        .join(" ")
}

thread_local! {
    /// M4DX_STEREO=sbs: `Pipeline::create` makes a right-eye variant (its vertex shader shifted).
    static STEREO_VS: std::cell::Cell<Option<[f32; 4]>> = const { std::cell::Cell::new(None) };
}

/// Runs `f` (a `Pipeline::create`) with the vertex shader's stereo shift `p` (stereo_sbs.rs).
pub fn with_stereo_vs<R>(p: [f32; 4], f: impl FnOnce() -> R) -> R {
    STEREO_VS.set(Some(p));
    let r = f();
    STEREO_VS.set(None);
    r
}

fn convert(device: &Device, code: &[u8], rootsig: Option<&RootSig>, int_rt_mask: u8, dual_source: bool) -> Result<Arc<Stage>, String> {
    convert_with(device, code, rootsig, &msc::Options { int_rt_mask, dual_source, ..Default::default() })
}

/// DXBC -> DXIL, the DXIL rewrites and MSC (through its cache unless `opts.no_cache`).
/// The shader's declared bindings for failures.csv: `<class><lower>-<upper> s<space>` joined by `;`.
fn describe_bindings(b: &[crate::sig::Binding]) -> String {
    use crate::sig::Class;
    b.iter()
        .map(|b| {
            let c = match b.class {
                Class::Srv => "t",
                Class::Uav => "u",
                Class::Cbv => "b",
                Class::Sampler => "s",
            };
            let u = if b.upper == u32::MAX { "-1".to_string() } else { b.upper.to_string() };
            format!("{c}{}-{u} s{}", b.lower, b.space)
        })
        .collect::<Vec<_>>()
        .join(";")
}

fn convert_rewritten(code: &[u8], rootsig: Option<&RootSig>, opts: &msc::Options, flags: u32, roots: &[[u32; 3]], hash: u64) -> Result<(msc::Converted, bool), String> {
    // SM 4/5 (FXC) bytecode goes through dxilconv first; MSC only takes DXIL.
    let converted;
    let code = if crate::dxilconv::is_dxbc_bytecode(code) {
        converted = crate::stats::timed(crate::stats::SHADER_REWRITE, || crate::dxilconv::convert(code))?;
        &converted[..]
    } else {
        code
    };
    // DXIL rewrites for what MSC 4.0b3 gets wrong or rejects (dxilconv::rw): the typed-buffer
    // pad, viewID, CalculateLOD in compute stages, raw-buffer per-component bounds. Raw bounds
    // need the root signature (root descriptors have no size to check against).
    let original = code;
    let mut complete = true;
    let rewritten;
    if let Some(s) = opts.stereo {
        crate::dxilconv::set_stereo(s);
    }
    if opts.target_sign != 0 {
        crate::dxilconv::set_target_sign(opts.target_sign);
    }
    let code = if flags != 0 {
        let r = crate::stats::timed(crate::stats::SHADER_REWRITE, || crate::dxilconv::rewrite_noted(code, flags, roots)).map(|(r, note)| {
            // rw::STEREO_PREV: which outputs the right-eye variant shifts besides SV_Position (#302).
            if !note.is_empty() {
                eprintln!("m4dx: shader {hash:016x}: {note}");
            }
            r
        });
        match r {
            Ok(Some((p, applied))) => {
                if opts.stereo.is_some() && applied & crate::dxilconv::rw::STEREO_SHIFT == 0 {
                    eprintln!("m4dx: stereo sbs: shader {hash:016x}: SV_Position not shifted (rewrite refused it): its right-eye draws land at the left eye's place");
                }
                if let Some(dir) = std::env::var_os("M4DX_TYPED_PAD_DUMP") {
                    let _ = std::fs::write(std::path::Path::new(&dir).join(format!("{hash:016x}.rw{applied:x}.dxil")), &p);
                    let _ = std::fs::write(std::path::Path::new(&dir).join(format!("{hash:016x}.orig.dxil")), code);
                }
                rewritten = p;
                &rewritten[..]
            }
            Ok(None) => {
                if opts.stereo.is_some() {
                    eprintln!("m4dx: stereo sbs: shader {hash:016x}: SV_Position not shifted (no rewrite applied): its right-eye draws land at the left eye's place");
                }
                code
            }
            Err(e) => {
                eprintln!("m4dx: shader {hash:016x}: {e}; using it as it is");
                complete = false;
                code
            }
        }
    } else {
        code
    };
    let c = match msc::get()?.convert_with(code, rootsig.map(|r| &r.ir), opts) {
        Ok(c) => c,
        // A rewritten shader MSC won't take: convert the original instead (it then behaves as
        // before the rewrites).
        Err(e) if !std::ptr::eq(code.as_ptr(), original.as_ptr()) => {
            eprintln!("m4dx: shader {hash:016x}: MSC rejected the DXIL rewrite ({e}); using the original");
            complete = false;
            msc::get()?.convert_with(original, rootsig.map(|r| &r.ir), opts)?
        }
        Err(e) => return Err(e),
    };
    Ok((c, complete))
}

fn convert_with(device: &Device, code: &[u8], rootsig: Option<&RootSig>, opts: &msc::Options) -> Result<Arc<Stage>, String> {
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
    // The rewrite flags first: with M4DX_PSO_CACHE, a hit under the pre-rewrite key skips the DXBC
    // conversion and the rewrites too.
    let mut flags = crate::dxilconv::rewrite_flags();
    let roots = match rootsig {
        Some(r) => r.root_descriptors(),
        None => {
            // They need the root signature: raw bounds its root descriptors, custom borders and array twins
            // their added table ranges.
            flags &= !(crate::dxilconv::rw::RAW_BOUNDS | crate::dxilconv::rw::RAW_LITE | crate::dxilconv::rw::CUSTOM_BORDER | crate::dxilconv::rw::ARRAY_TWINS);
            Vec::new()
        }
    };
    if !opts.cull_to_clip {
        flags &= !crate::dxilconv::rw::CULL_TO_CLIP;
    }
    flags = crate::dxilconv::flags_for(flags, code);
    match opts.rt_samples {
        Some(n) if flags & crate::dxilconv::rw::RT_SAMPLES != 0 => flags |= crate::dxilconv::rw::rt_samples(n),
        _ => flags &= !crate::dxilconv::rw::RT_SAMPLES,
    }
    if opts.target_sign == 0 {
        flags &= !crate::dxilconv::rw::TARGET_SIGN;
    }
    if opts.stereo.is_some() {
        if !crate::dxilconv::has_stereo() {
            return Err("this dxilconv has no STEREO_SHIFT rewrite".into());
        }
        flags |= crate::dxilconv::rw::STEREO_SHIFT;
        if crate::dxilconv::stereo_prev() {
            flags |= crate::dxilconv::rw::STEREO_PREV;
        }
    }
    let pre_key = if crate::pso_cache::enabled() && opts.stage_in.is_none() {
        crate::shader_cache::key_pre(code, rootsig.map_or(0, |r| r.ir.1), flags, &roots, opts)
    } else {
        None
    };
    // M4DX_PSO_STAGES: the converted shader from memory, or convert it holding its slot (concurrent
    // requests for it wait). Debug replacement and dumps bypass the memo (they're read per call).
    let memo = pre_key.as_ref().filter(|_| stage_memo_cap() > 0 && std::env::var_os("M4DX_SHADER_REPLACE").is_none() && std::env::var_os("M4DX_SHADER_DUMP").is_none() && std::env::var_os("M4DX_DUMP_REFLECTION").is_none()).map(|k| stage_slot(k.id));
    let mut held = memo.as_ref().map(|s| s.lock().unwrap_or_else(|e| e.into_inner()));
    if let Some(s) = held.as_ref().and_then(|g| (**g).clone()) {
        crate::stats::count(crate::stats::STAGE_MEMO_HIT, 1);
        return Ok(s);
    }
    let c = match pre_key.as_ref().and_then(|k| crate::stats::timed(crate::stats::MSC_CACHE_LOAD, || crate::shader_cache::load(k))) {
        Some(c) => {
            crate::stats::count(crate::stats::MSC_CACHE_HIT, 1);
            c
        }
        None => {
            let (c, complete) = convert_rewritten(code, rootsig, &msc::Options { no_cache: pre_key.is_some(), ..*opts }, flags, &roots, hash).inspect_err(|e| {
                if crate::msc_dump::on() {
                    crate::msc_dump::failure(hash, e, &rootsig.map_or(String::new(), |r| r.src.describe()), &crate::sig::bindings(code).map_or(String::new(), |b| describe_bindings(&b)));
                }
            })?;
            // Without its rewrites a shader can read wrong data (typed-buffer pads): not kept, so every start says so.
            if let Some(k) = pre_key.as_ref().filter(|_| complete) {
                crate::shader_cache::store(k, &c);
            }
            c
        }
    };
    // M4DX_MSC_DUMP: everything this conversion depends on except the converter itself.
    let variant = if crate::msc_dump::on() {
        let o = |v: Option<u32>| v.map_or(u64::MAX, |t| t as u64).to_le_bytes();
        let v = crate::msc_dump::variant(&[
            &rootsig.map_or(0, |r| r.ir.1).to_le_bytes(),
            &flags.to_le_bytes(),
            &roots.iter().flatten().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>(),
            &[opts.int_rt_mask, opts.dual_source as u8, opts.cull_to_clip as u8, opts.stage_in.is_some() as u8],
            &o(opts.emulation),
            &o(opts.sample_mask),
            &o(opts.rt_samples),
        ]);
        crate::msc_dump::shader(hash, v, code.len(), &c);
        v
    } else {
        0
    };
    let new_lib = |bytes: &[u8]| {
        let data = dispatch2::DispatchData::from_bytes(bytes);
        crate::stats::timed(crate::stats::MTL_LIBRARY, || device.mtl.newLibraryWithData_error(&data)).map_err(|e| format!("newLibraryWithData: {e:?}"))
    };
    let lib = new_lib(&c.metallib)?;
    let stage_in = match &c.stage_in {
        Some(b) => Some(new_lib(b)?),
        None => None,
    };
    if crate::env_on("M4DX_DUMP_REFLECTION") {
        eprintln!("m4dx: reflection {hash:016x} {}: {}", c.entry_point, c.reflection_json);
    }
    let reflection = serde_json::from_str(&c.reflection_json).unwrap_or(serde_json::Value::Null);
    let id = if crate::pso_cache::enabled() {
        crate::pso_cache::library_id(&c.metallib, &c.entry_point) ^ c.stage_in.as_deref().map_or(0, |b| crate::pso_cache::library_id(b, "stage_in").rotate_left(1))
    } else {
        0
    };
    let s = Arc::new(Stage { lib, entry: c.entry_point, id, reflection, tg_size: c.tg_size, hash, variant, stage_in, vs_output_size: c.vs_output_size, gs: c.gs, hs: c.hs, ds: c.ds });
    if let Some(g) = held.as_mut() {
        **g = Some(s.clone());
    }
    Ok(s)
}

/// The render pipeline state for `desc`: created now, or with M4DX_PSO_DEFER queued on the PSO pool
/// from a copy of the descriptor (the caller keeps `desc` for depth variants).
fn render_state(device: &Device, desc: &VariantDesc, key: Option<u128>, what: &'static str) -> Result<crate::pso_defer::Lazy<ProtocolObject<dyn MTLRenderPipelineState>>, String> {
    fn rd(d: &VariantDesc) -> crate::pso_cache::RenderDesc<'_> {
        match d {
            VariantDesc::Render(d) => crate::pso_cache::RenderDesc::Render(d),
            VariantDesc::Mesh(d) => crate::pso_cache::RenderDesc::Mesh(d),
        }
    }
    if !crate::pso_defer::enabled() {
        return crate::pso_cache::render(&device.mtl, rd(desc), key).map(crate::pso_defer::Lazy::ready).map_err(|e| format!("{what}: {e:?}"));
    }
    use objc2_foundation::NSCopying;
    let copy = crate::pso_defer::SendBox(match desc {
        VariantDesc::Render(d) => VariantDesc::Render(d.copy()),
        VariantDesc::Mesh(d) => VariantDesc::Mesh(d.copy()),
    });
    let dev = Mtl(device.mtl.0.clone());
    Ok(crate::pso_defer::Lazy::defer(
        what,
        Box::new(move || {
            let copy = copy;
            crate::pso_cache::render(&dev, rd(&copy.0), key).map_err(|e| format!("{what}: {e:?}"))
        }),
    ))
}

/// A 32-bit-per-component vertex format read as the shader input's component type (1 uint,
/// 2 int, 3 float): the same bits, as D3D12 hands them over. Other formats stay as they are.
fn retype_vertex_format(f: MTLVertexFormat, component_type: u32) -> MTLVertexFormat {
    use MTLVertexFormat as V;
    let n = match f {
        V::Float | V::UInt | V::Int => 0,
        V::Float2 | V::UInt2 | V::Int2 => 1,
        V::Float3 | V::UInt3 | V::Int3 => 2,
        V::Float4 | V::UInt4 | V::Int4 => 3,
        _ => return f,
    };
    let table = match component_type {
        1 => [V::UInt, V::UInt2, V::UInt3, V::UInt4],
        2 => [V::Int, V::Int2, V::Int3, V::Int4],
        3 => [V::Float, V::Float2, V::Float3, V::Float4],
        _ => return f,
    };
    table[n]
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

/// Colour/depth attachments, sample count and alpha-to-coverage: the same on a vertex
/// (MTLRenderPipelineDescriptor) and a mesh (MTLMeshRenderPipelineDescriptor) pipeline.
macro_rules! set_attachments {
    ($d:expr, $p:expr, $blend:expr, $rts:expr, $dual:expr, $renderable:expr, $depth_fmt:expr, $atoc:expr) => {{
        let (d, p) = ($d, $p);
        for i in 0..$rts {
            // Formats that can't be render targets (block-compressed) are accepted by D3D12 and ignored.
            let Some(fmt) = $renderable(i) else { continue };
            if $dual && i > 0 {
                continue;
            }
            let ca = unsafe { d.colorAttachments().objectAtIndexedSubscript(i) };
            ca.setPixelFormat(fmt);
            let b = &$blend[i];
            ca.setWriteMask(MTLColorWriteMask(
                (if b.write_mask & 1 != 0 { MTLColorWriteMask::Red.0 } else { 0 })
                    | (if b.write_mask & 2 != 0 { MTLColorWriteMask::Green.0 } else { 0 })
                    | (if b.write_mask & 4 != 0 { MTLColorWriteMask::Blue.0 } else { 0 })
                    | (if b.write_mask & 8 != 0 { MTLColorWriteMask::Alpha.0 } else { 0 }),
            ));
            // Metal rejects blending on integer formats; D3D12 ignores it on RTs the PS doesn't write.
            if b.enable != 0 && crate::formats::component_kind(fmt) == 'f' {
                ca.setBlendingEnabled(true);
                ca.setSourceRGBBlendFactor(blend_factor(b.src));
                ca.setDestinationRGBBlendFactor(blend_factor(b.dst));
                ca.setRgbBlendOperation(blend_op(b.op));
                ca.setSourceAlphaBlendFactor(blend_factor(b.src_alpha));
                ca.setDestinationAlphaBlendFactor(blend_factor(b.dst_alpha));
                ca.setAlphaBlendOperation(blend_op(b.op_alpha));
            }
        }
        if let Some(f) = $depth_fmt {
            d.setDepthAttachmentPixelFormat(f);
            if has_stencil(f) {
                d.setStencilAttachmentPixelFormat(f);
            }
        }
        #[allow(unused_unsafe)]
        unsafe { d.setRasterSampleCount(p.sample_count.max(1) as _) };
        d.setAlphaToCoverageEnabled($atoc);
    }};
}

/// The input layout as MSC's stage-in synthesis takes it (semantic names split from their index).
fn stage_in_layout(inputs: &[wire::m4dx_input_element]) -> Result<(Box<IRVersionedInputLayoutDescriptor>, Vec<std::ffi::CString>), String> {
    if inputs.len() > 31 {
        return Err("more than 31 input elements".into());
    }
    let mut desc: Box<IRVersionedInputLayoutDescriptor> = Box::new(unsafe { std::mem::zeroed() });
    desc.version = IRInputLayoutDescriptorVersion_1;
    let mut names = Vec::with_capacity(inputs.len());
    let d = unsafe { &mut desc.__bindgen_anon_1.desc_1_0 };
    for (i, e) in inputs.iter().enumerate() {
        let full = cstr(&e.semantic);
        let suffix = e.semantic_index.to_string();
        let name = full.strip_suffix(suffix.as_str()).unwrap_or(full).to_ascii_uppercase();
        names.push(std::ffi::CString::new(name).map_err(|_| "bad semantic name")?);
        d.semanticNames[i] = names[i].as_ptr();
        d.inputElementDescs[i] = IRInputElementDescriptor1 {
            semanticIndex: e.semantic_index,
            format: e.format as _,
            inputSlot: e.slot,
            alignedByteOffset: e.offset,
            instanceDataStepRate: if e.per_instance != 0 { e.step_rate } else { 0 },
            inputSlotClass: if e.per_instance != 0 { IRInputClassificationPerInstanceData } else { IRInputClassificationPerVertexData } as _,
        };
    }
    d.numElements = inputs.len() as u32;
    Ok((desc, names))
}

/// `fragment void f() {}`: stands in for a missing pixel shader where Metal needs one (mesh pipelines).
fn null_fragment(device: &crate::device::Device) -> Result<Retained<ProtocolObject<dyn MTLFunction>>, String> {
    device
        .null_fragment
        .get_or_init(|| {
            let src = NSString::from_str("fragment void m4dx_null_fragment() {}");
            let lib = device.mtl.newLibraryWithSource_options_error(&src, None).map_err(|e| format!("null fragment: {e:?}"))?;
            function(&lib, "m4dx_null_fragment", None).map(Mtl)
        })
        .as_ref()
        .map(|f| f.0.clone())
        .map_err(|e| e.clone())
}

fn function(lib: &ProtocolObject<dyn MTLLibrary>, name: &str, constants: Option<&MTLFunctionConstantValues>) -> Result<Retained<ProtocolObject<dyn MTLFunction>>, String> {
    let n = NSString::from_str(name);
    match constants {
        Some(c) => lib.newFunctionWithName_constantValues_error(&n, c).map_err(|e| format!("function {name}: {e:?}")),
        None => lib.newFunctionWithName(&n).ok_or_else(|| format!("function {name} missing")),
    }
}

fn set_bool(c: &MTLFunctionConstantValues, name: &str, v: bool) {
    unsafe { c.setConstantValue_type_withName(std::ptr::NonNull::from(&v).cast(), MTLDataType::Bool, &NSString::from_str(name)) };
}
fn set_int(c: &MTLFunctionConstantValues, name: &str, v: i32) {
    unsafe { c.setConstantValue_type_withName(std::ptr::NonNull::from(&v).cast(), MTLDataType::Int, &NSString::from_str(name)) };
}
fn set_float(c: &MTLFunctionConstantValues, name: &str, v: f32) {
    unsafe { c.setConstantValue_type_withName(std::ptr::NonNull::from(&v).cast(), MTLDataType::Float, &NSString::from_str(name)) };
}

fn linked(fns: &[&ProtocolObject<dyn MTLFunction>]) -> Retained<MTLLinkedFunctions> {
    let l = MTLLinkedFunctions::new();
    l.setFunctions(Some(&objc2_foundation::NSArray::from_slice(fns)));
    l
}

/// The Metal depth-stencil states of a pipeline, indexed like `Pipeline::depth_stencil`.
fn depth_stencil_states(device: &Device, p: &wire::m4dx_pipeline_create_graphics_params) -> [Option<Mtl<ProtocolObject<dyn MTLDepthStencilState>>>; 4] {
    let ds_state = |ro: usize| {
        let dd = MTLDepthStencilDescriptor::new();
        if p.depth_enable != 0 {
            dd.setDepthCompareFunction(compare(p.depth_func));
            dd.setDepthWriteEnabled(p.depth_write != 0 && ro & 1 == 0);
        }
        if p.stencil_enable != 0 {
            for (front, s) in [(true, &p.stencil_front), (false, &p.stencil_back)] {
                let sd = MTLStencilDescriptor::new();
                sd.setStencilFailureOperation(stencil_op(s[0]));
                sd.setDepthFailureOperation(stencil_op(s[1]));
                sd.setDepthStencilPassOperation(stencil_op(s[2]));
                sd.setStencilCompareFunction(compare(s[3]));
                // Bits 0-7 front; bit 16 marks a separate back-face mask in bits 8-15 (DEPTH_STENCIL2).
                let face = |m: u32| if !front && m & 0x10000 != 0 { (m >> 8) & 0xff } else { m & 0xff };
                sd.setReadMask(face(p.stencil_read_mask));
                sd.setWriteMask(if ro & 2 == 0 { face(p.stencil_write_mask) } else { 0 });
                if front { dd.setFrontFaceStencil(Some(&sd)) } else { dd.setBackFaceStencil(Some(&sd)) }
            }
        }
        device.mtl.newDepthStencilStateWithDescriptor(&dd).map(Mtl)
    };
    let writes = (p.depth_enable != 0 && p.depth_write != 0, p.stencil_enable != 0 && p.stencil_write_mask & 0xffff != 0);
    let rw = ds_state(0);
    let dup = || rw.as_ref().map(|m| Mtl(m.0.clone()));
    // Variants only where a read-only flag changes something.
    let pick = |ro: usize| if (writes.0 && ro & 1 != 0) || (writes.1 && ro & 2 != 0) { ds_state(ro) } else { dup() };
    [dup(), pick(1), pick(2), pick(3)]
}

impl Pipeline {
    pub fn create(device: &Arc<Device>, p: &wire::m4dx_pipeline_create_graphics_params, rootsig: Option<Arc<RootSig>>) -> Result<Pipeline, String> {
        let vs_code: &[u8] = slice(p.vs, p.vs_size as u32);
        let ps_code: &[u8] = slice(p.ps, p.ps_size as u32);
        let mut gs_code: &[u8] = slice(p.gs, p.gs_size as u32);
        // D3D12 fails PSOs whose stages don't link (on the application's shaders, before stream
        // output adds its own GS).
        crate::sig::check_pipeline(vs_code, slice(p.hs, p.hs_size as u32), slice(p.ds, p.ds_size as u32), gs_code, ps_code)?;
        if let Some(rs) = &rootsig {
            for code in [vs_code, slice(p.hs, p.hs_size as u32), slice(p.ds, p.ds_size as u32), gs_code, ps_code] {
                rs.src.check_bindings(code)?;
            }
        }
        // Stream output writes through UAVs in the vertex-side stages. Writes are per stage, from the
        // DXIL (sig::writes_uavs); computed once here, the draws read the flags.
        let geo_stages = [vs_code, slice(p.hs, p.hs_size as u32), slice(p.ds, p.ds_size as u32), gs_code];
        let geo_writes_uavs = p.so_entry_count != 0 || geo_stages.iter().any(|c| crate::sig::writes_uavs(c));
        let geo_uav_access = p.so_entry_count != 0 || geo_stages.iter().any(|c| crate::sig::accesses_uavs(c));
        let writes_uavs = geo_writes_uavs || crate::sig::writes_uavs(ps_code);
        let uav_access = geo_uav_access || crate::sig::accesses_uavs(ps_code);
        crate::passlog::line(|| format!("A {} {} {} {}", geo_uav_access as u8, geo_writes_uavs as u8, crate::sig::accesses_uavs(ps_code) as u8, writes_uavs as u8));
        // D3D12_SHADER_VISIBILITY: vertex 1, hull 2, domain 3, geometry 4. Stream output's own GS and
        // root UAVs: any (its root signature is a derived one, whose hash differs).
        let mut rr_geo = RootSig::srv_uav_use(
            rootsig.as_deref(),
            &[(vs_code, Some(1)), (slice(p.hs, p.hs_size as u32), Some(2)), (slice(p.ds, p.ds_size as u32), Some(3)), (gs_code, Some(4))],
            crate::sig::dxbc_decl_bindings() >= 2,
        );
        if p.so_entry_count != 0 {
            rr_geo.access = true;
            rr_geo.any = true;
            rr_geo.slots.clear();
        }
        // D3D12_SHADER_VISIBILITY_PIXEL = 5.
        let rtc_ps = if crate::rtc::mode() != 0 { RootSig::srv_uav_use(rootsig.as_deref(), &[(ps_code, Some(5))], crate::sig::dxbc_decl_bindings() >= 1) } else { Default::default() };
        let geo_reads = p.so_entry_count != 0
            || [vs_code, slice(p.hs, p.hs_size as u32), slice(p.ds, p.ds_size as u32), gs_code].iter().any(|c| crate::sig::reads_resources(c));
        // Stream output: a generated pass-through GS (so.rs) and a root signature with its UAVs.
        let so_entries: &[wire::m4dx_so_entry] = slice(p.so_entries, p.so_entry_count);
        // What the generated GS reads: the VS outputs and the input topology, or after tessellation
        // the DS outputs and the tessellator's output primitive.
        let (so_source, so_topology) = if p.hs_size != 0 {
            (slice(p.ds, p.ds_size as u32), if so_entries.is_empty() { None } else { crate::sig::tess_output_primitive(slice(p.hs, p.hs_size as u32)) })
        } else {
            (vs_code, Some(p.topology_type).filter(|t| (1..=3).contains(t)))
        };
        let mut strides = [0u32; 4];
        for i in 0..(p.so_stride_count as usize).min(4) {
            strides[i] = p.so_strides[i];
        }
        // An application GS: instrument it to stage its stream-0 vertices (sogs.rs).
        let app_gs = if so_entries.is_empty() || gs_code.is_empty() {
            None
        } else {
            match crate::sogs::instrument(gs_code, so_entries, &strides) {
                Ok(i) => Some(i),
                Err(e) => {
                    eprintln!("m4dx: stream output after this application GS is not supported ({e}; ignored)");
                    None
                }
            }
        };
        let so_unsupported = !so_entries.is_empty() && app_gs.is_none() && (!gs_code.is_empty() || so_topology.is_none());
        if so_unsupported && gs_code.is_empty() {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| eprintln!("m4dx: stream output with an undefined topology type is not supported yet (ignored)"));
        }
        // Instanced SO draws are split per instance (queue.rs emu_draw), so primitives land in
        // instance order: the GS can't see the draw instance. SV_InstanceID then takes the
        // instance from the info buffer, and per-instance vertex data must step by 1 (the split
        // draws move the start instance).
        let so_active = app_gs.is_some() || (!so_entries.is_empty() && !so_unsupported);
        let inputs_step_1 = slice::<wire::m4dx_input_element>(p.input, p.input_count).iter().all(|e| e.per_instance == 0 || e.step_rate == 1);
        let (offset_vs, split_instances) = if so_active && inputs_step_1 {
            match crate::sogs::offset_instance_id(vs_code) {
                Ok(v) => (v, true),
                Err(e) => {
                    eprintln!("m4dx: stream output: SV_InstanceID can't be offset ({e}); instanced SO draws stay unordered");
                    (None, false)
                }
            }
        } else {
            (None, false)
        };
        let vs_code: &[u8] = offset_vs.as_deref().unwrap_or(vs_code);
        let (so_gs, so_state, rootsig) = if let Some(g) = app_gs {
            let rs = rootsig.as_ref().ok_or("stream output needs a root signature")?;
            let derived = Arc::new(rs.with_root_uavs(crate::so::EXTRA_UAVS, crate::so::SPACE)?);
            let app = crate::so::AppGs { entries: g.entries, record_bytes: g.record_bytes, verts: g.verts, max_records: g.max_records };
            (Some(g.dxil), Some((crate::so::SoState { strides, verts: g.verts, app_gs: Some(app), split_instances }, rs.param_count())), Some(derived))
        } else if so_entries.is_empty() || so_unsupported {
            (None, None, rootsig)
        } else {
            let rs = rootsig.as_ref().ok_or("stream output needs a root signature")?;
            let derived = Arc::new(rs.with_root_uavs(crate::so::EXTRA_UAVS, crate::so::SPACE)?);
            let sig = crate::so::output_signature(so_source).ok_or("no VS/DS output signature")?;
            let so_topology = so_topology.unwrap_or(3);
            let rasterize = p.so_rasterized_stream == 0;
            let hlsl = crate::so::passthrough_gs(&sig, so_topology, so_entries, &strides, rasterize)?;
            if crate::env_flags::trace() {
                eprintln!("m4dx: stream-output GS:\n{hlsl}");
            }
            let dxil = crate::dxc::compile(&hlsl, "gs_6_0")?;
            let verts = match so_topology {
                1 => 1,
                2 => 2,
                _ => 3,
            };
            (Some(dxil), Some((crate::so::SoState { strides, verts, app_gs: None, split_instances }, rs.param_count())), Some(derived))
        };
        if let Some(g) = &so_gs {
            gs_code = g;
        }
        // M4DX_GS_PASSTHRU: a GS that only routes triangles to a render-target slice is dropped, the VS
        // writing the slice index itself (gs_passthru.rs). D3D12's checks above ran on the original stages.
        let passthru_vs;
        let mut vs_code = vs_code;
        if !gs_code.is_empty() && so_gs.is_none() && p.hs_size == 0 && p.topology_type == 3 && crate::gs_passthru::enabled() {
            match crate::gs_passthru::rewrite(vs_code, gs_code, ps_code) {
                Ok(v) => {
                    if crate::env_flags::trace() {
                        eprintln!("m4dx: GS {:016x} dropped (pass-through to a slice; VS {:016x} writes the index)", shader_hash(gs_code), shader_hash(vs_code));
                    }
                    passthru_vs = v;
                    vs_code = &passthru_vs;
                    gs_code = &[];
                }
                Err(why) => {
                    if crate::env_flags::trace() {
                        eprintln!("m4dx: GS {:016x} kept: {why}", shader_hash(gs_code));
                    }
                }
            }
        }
        let hs_code: &[u8] = slice(p.hs, p.hs_size as u32);
        let ds_code: &[u8] = slice(p.ds, p.ds_size as u32);
        if vs_code.is_empty() {
            return Err("no vertex shader".into());
        }
        if hs_code.is_empty() != ds_code.is_empty() {
            return Err("hull and domain shaders must come together".into());
        }
        let tess = !hs_code.is_empty();
        let emulated = tess || !gs_code.is_empty();
        let inputs: &[wire::m4dx_input_element] = slice(p.input, p.input_count);
        // Emulated pipelines: every stage compiled with emulation and the pipeline's input topology
        // (D3D12_PRIMITIVE_TOPOLOGY_TYPE 1..4 = IRInputTopology point, line, triangle, patch).
        // D3D12 doesn't check PrimitiveTopologyType against the stages (vkd3d's
        // test_nop_tessellation_shaders creates HS/DS pipelines with TRIANGLE); tessellation
        // pipelines always take patches.
        let emulation = emulated.then_some(if tess { 4 } else { p.topology_type });
        let layout = if emulated { Some(stage_in_layout(inputs)?) } else { None };
        // Cull distances (Metal has none) become clip distances in the last stage before the
        // rasterizer, when it writes any (dxilconv::rw::CULL_TO_CLIP).
        let last_code = if !gs_code.is_empty() { gs_code } else if tess { ds_code } else { vs_code };
        let culls = crate::sig::writes_cull_distance(last_code);
        // A pixel shader reading SV_CullDistance would see the renamed clip elements (+-1, or an
        // unlinked varying): leave such pipelines' cull distances alone (ignored, as before).
        let culls = culls && !crate::sig::reads_cull_distance(ps_code) || {
            if culls {
                static PS_READS: std::sync::Once = std::sync::Once::new();
                PS_READS.call_once(|| eprintln!("m4dx: SV_CullDistance ignored (the pixel shader reads it)"));
            }
            false
        };
        if culls && crate::dxilconv::rewrite_flags() & crate::dxilconv::rw::CULL_TO_CLIP == 0 {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| eprintln!("m4dx: SV_CullDistance ignored (this dxilconv has no CULL_TO_CLIP rewrite)"));
        }
        let cull_in = |code: &[u8]| culls && std::ptr::eq(code.as_ptr(), last_code.as_ptr());
        let vs = convert_with(
            device,
            vs_code,
            rootsig.as_deref(),
            &msc::Options {
                emulation,
                stage_in: layout.as_ref().map(|l| &*l.0),
                cull_to_clip: cull_in(vs_code),
                stereo: if emulated { None } else { STEREO_VS.get() },
                ..Default::default()
            },
        )?;
        let int_rt_mask = (0..(p.rt_count as usize).min(8))
            .filter(|&i| mtl_format(p.rt_formats[i]).is_some_and(|f| crate::formats::component_kind(f) != 'f'))
            .fold(0u8, |m, i| m | 1 << i);
        let target_sign = if int_rt_mask == 0 { 0 } else { crate::sig::target_sign(ps_code, |i| (i < p.rt_count as usize).then(|| mtl_format(p.rt_formats[i]).map(crate::formats::component_kind)).flatten()) };
        let dual_source = p.blend[0].enable != 0 && [p.blend[0].src, p.blend[0].dst, p.blend[0].src_alpha, p.blend[0].dst_alpha].iter().any(|f| (16..=19).contains(f));
        let mut src1_undefined = false;
        let ps = if ps_code.is_empty() {
            None
        } else {
            let samples = p.sample_count.clamp(1, 32);
            let all = if samples >= 32 { u32::MAX } else { (1u32 << samples) - 1 };
            let sample_mask = if p.sample_mask & all != all { Some(p.sample_mask) } else { None };
            let o = msc::Options { int_rt_mask, target_sign, dual_source, emulation, stage_in: None, sample_mask, rt_samples: Some(samples), cull_to_clip: false, no_cache: false, stereo: None };
            match convert_with(device, ps_code, rootsig.as_deref(), &o) {
                // MSC only forces dual-source blending on shaders writing SV_Target0/1. D3D12 also
                // accepts a PS writing more targets when only RT 0 is bound (vkd3d
                // test_dual_source_blending); the second source is then undefined.
                Err(e) if dual_source && e.contains("dual-source") => {
                    static ONCE: std::sync::Once = std::sync::Once::new();
                    ONCE.call_once(|| eprintln!("m4dx: {e} (converting without it; the second blend source is undefined)"));
                    src1_undefined = true;
                    Some(convert_with(device, ps_code, rootsig.as_deref(), &msc::Options { dual_source: false, ..o })?)
                }
                r => Some(r?),
            }
        };
        let other = |code: &[u8]| -> Result<Option<Arc<Stage>>, String> {
            if code.is_empty() {
                Ok(None)
            } else {
                convert_with(device, code, rootsig.as_deref(), &msc::Options { emulation, cull_to_clip: cull_in(code), ..Default::default() }).map(Some)
            }
        };
        let gs = other(gs_code)?;
        let hs = other(hs_code)?;
        let ds = other(ds_code)?;
        // The GS input primitive (IRInputPrimitive: 1 point, 2 line, 3 triangle, 6 line-adj,
        // 7 triangle-adj) must match the topology type, or with tessellation the tessellator's
        // output (no adjacency then). D3D12 fails such PSOs (vkd3d test_gs_topology_mismatch).
        if let Some(gi) = gs.as_ref().and_then(|g| g.gs) {
            let (class, adj) = match gi.input_primitive {
                1 => (1, false),
                2 => (2, false),
                3 => (3, false),
                6 => (2, true),
                7 => (3, true),
                _ => (0, false),
            };
            let want = match hs.as_ref().and_then(|h| h.hs) {
                Some(hi) => (if adj { 0 } else { hi.tessellator_output_primitive.min(3) }, "the tessellator output"),
                None => (p.topology_type, "PrimitiveTopologyType"),
            };
            if class != 0 && class != want.0 {
                return Err(format!("GS input primitive {} doesn't match {}", gi.input_primitive, want.1));
            }
        }
        let skip = [Some(&vs), ps.as_ref(), gs.as_ref(), hs.as_ref(), ds.as_ref()].iter().flatten().any(|s| skipped(s.hash));

        // Reject what Metal would assert on (D3D12 fails these PSOs with E_INVALIDARG too).
        let rts = (p.rt_count as usize).min(8);
        let renderable = |i: usize| mtl_format(p.rt_formats[i]).filter(|f| crate::formats::block_info(*f).is_none());
        let src1 = |b: &wire::m4dx_blend_rt| b.enable != 0 && [b.src, b.dst, b.src_alpha, b.dst_alpha].iter().any(|f| (16..=19).contains(f));
        // Dual-source blending: only RT 0 may be written. RT formats the PS doesn't write are allowed
        // (and dropped from the Metal pipeline); blending SRC1 into an RT other than 0 is not.
        let ps_rts = ps.as_ref().and_then(|p| p.reflection["state"]["num_render_targets"].as_u64()).unwrap_or(8) as usize;
        let dual = src1(&p.blend[0]);
        // Without a second source output, Metal rejects SRC1 blend factors: use the first source.
        let mut blend = p.blend;
        if src1_undefined {
            for b in blend.iter_mut() {
                for f in [&mut b.src, &mut b.dst, &mut b.src_alpha, &mut b.dst_alpha] {
                    if (16..=19).contains(f) {
                        *f -= 13; // D3D12_BLEND_SRC1_COLOR.. -> D3D12_BLEND_SRC_COLOR..
                    }
                }
            }
        }
        if dual && (1..rts.min(ps_rts)).any(|i| renderable(i).is_some()) {
            return Err("dual-source blending with more than one render target".into());
        }
        // Only RTs the pixel shader writes count (D3D12 accepts blending on an integer RT the PS doesn't write).
        for i in 0..rts.min(ps_rts) {
            if p.blend[i].enable != 0 && renderable(i).is_some_and(|f| crate::formats::component_kind(f) != 'f') {
                return Err(format!("blending enabled on integer render target {i}"));
            }
        }
        // A pixel shader that exports SV_Coverage turns alpha-to-coverage off: D3D12 then takes the
        // exported mask as it is (vkd3d test_coverage_export_atoc, alpha 0 with masks 0x2..0xf),
        // while Metal ANDs its alpha mask into it. vkd3d-proton does the same (state.c,
        // VKD3D_SHADER_META_FLAG_EXPORTS_SAMPLE_MASK).
        let atoc = p.alpha_to_coverage != 0 && !crate::sig::exports_coverage(ps_code);
        // Depth-aware mapping (typeless R32 -> Depth32Float...); a non-depth DSVFormat is ignored.
        let depth_fmt = crate::formats::texture_format(p.dsv_format, true).filter(|f| crate::formats::is_depth(*f));
        // DSVFormat UNKNOWN with depth/stencil testing: keep the descriptor for depth-format
        // variants (only these pipelines pay for it).
        let want_variants = depth_fmt.is_none() && (p.depth_enable != 0 || p.stencil_enable != 0);

        // M4DX_PSO_CACHE: everything the Metal descriptor below is built from (not the state Metal
        // sets per draw: rasterizer, depth-stencil, bias, sample mask (in the PS), strip cut).
        // `ids` false (M4DX_MSC_DUMP only): each shader's conversion variant instead of its converted code,
        // so the same pipeline gets the same value under another MSC.
        let pso_key = |ids: bool| {
            let mut h = crate::pso_cache::key_start(&device.mtl);
            for s in [Some(&vs), ps.as_ref(), gs.as_ref(), hs.as_ref(), ds.as_ref()] {
                match s {
                    Some(s) => {
                        let id: u128 = if ids { s.id } else { s.variant as u128 };
                        h.field(&id.to_le_bytes()).field(&s.hash.to_le_bytes())
                    }
                    None => h.field(&[]),
                };
            }
            h.field(&[emulated as u8, tess as u8, dual as u8, atoc as u8]).field(&[rts as u32, p.sample_count, p.topology_type].map(u32::to_le_bytes).concat());
            h.field(&p.rt_formats.map(u32::to_le_bytes).concat()).field(raw(&blend)).field(&(depth_fmt.map_or(u64::MAX, |f| f.0 as u64)).to_le_bytes());
            h.field(raw(inputs));
            h.finish()
        };
        let key = crate::pso_cache::enabled().then(|| pso_key(true));
        let dump = |kind: &str| {
            if crate::msc_dump::on() {
                let st: Vec<(u64, u64)> = [Some(&vs), ps.as_ref(), gs.as_ref(), hs.as_ref(), ds.as_ref()].iter().flatten().map(|s| (s.hash, s.variant)).collect();
                crate::msc_dump::render(kind, key, pso_key(false), &crate::msc_dump::stages(&st));
            }
        };
        let state = &vs.reflection["state"];
        let needs_draw_params = state["needs_draw_params"].as_bool().unwrap_or(false);
        let mut vb_slots = 0u32;
        let (state, emu, vdesc) = if emulated {
            let stage_in_lib = vs.stage_in.as_ref().ok_or("no stage-in function")?;
            let stage_in = function(stage_in_lib, "irconverter_stage_in_shader", None)
                .or_else(|_| {
                    let names = stage_in_lib.functionNames();
                    let first = names.firstObject().ok_or("stage-in library is empty")?;
                    function(stage_in_lib, &first.to_string(), None)
                })?;
            let d = MTLMeshRenderPipelineDescriptor::new();
            let k = MTLFunctionConstantValues::new();
            set_bool(&k, "tessellationEnabled", tess);
            let object = function(&vs.lib, &format!("{}.dxil_irconverter_object_shader", vs.entry), Some(&k))?;
            unsafe { d.setObjectFunction(Some(&object)) };
            // Metal requires a fragment function in a mesh pipeline; D3D12 depth-only passes have no PS.
            let f = match &ps {
                Some(ps) => function(&ps.lib, &ps.entry, None)?,
                None => null_fragment(device)?,
            };
            unsafe { d.setFragmentFunction(Some(&f)) };
            let emu = if tess {
                let (hs, ds) = (hs.as_ref().unwrap(), ds.as_ref().unwrap());
                let hi = hs.hs.ok_or("no hull shader reflection")?;
                let di = ds.ds.ok_or("no domain shader reflection")?;
                let hk = MTLFunctionConstantValues::new();
                set_int(&hk, "vertex_shader_output_size_fc", vs.vs_output_size as i32);
                set_float(&hk, "max_tessellation_factor_fc", hi.max_tessellation_factor);
                let hull = function(&hs.lib, "irconverter_hull_shader", Some(&hk))?;
                let tessellator = function(&hs.lib, "irconverter_tessellator", Some(&hk))?;
                let domain = function(&ds.lib, "irconverter_dxil_domain_shader", None)?;
                let (mesh, gs_prims, gs_instances) = match &gs {
                    Some(g) => {
                        let gi = g.gs.ok_or("no geometry shader reflection")?;
                        let gk = MTLFunctionConstantValues::new();
                        set_bool(&gk, "tessellationEnabled", true);
                        set_bool(&gk, "streamOutEnabled", false);
                        set_int(&gk, "vertex_shader_output_size_fc", vs.vs_output_size as i32);
                        (function(&g.lib, &g.entry, Some(&gk))?, gi.max_input_primitives_per_mesh_threadgroup, gi.instance_count.max(1))
                    }
                    None => {
                        let name = match hi.tessellator_output_primitive {
                            1 => "irconverter_domain_shader_point_passthrough",
                            2 => "irconverter_domain_shader_line_passthrough",
                            _ => "irconverter_domain_shader_triangle_passthrough",
                        };
                        (function(&ds.lib, name, None)?, di.max_input_prims_per_mesh_threadgroup, 1)
                    }
                };
                unsafe { d.setMeshFunction(Some(&mesh)) };
                d.setObjectLinkedFunctions(Some(&linked(&[&stage_in, &hull])));
                d.setMeshLinkedFunctions(Some(&linked(&[&tessellator, &domain])));
                Emu::Tessellation(crate::gsemu::TessellationConfig {
                    output_primitive: hi.tessellator_output_primitive,
                    vs_output_size_in_bytes: vs.vs_output_size,
                    gs_max_input_primitives_per_mesh_threadgroup: gs_prims,
                    hs_max_patches_per_object_threadgroup: hi.max_patches_per_object_threadgroup,
                    hs_input_control_point_count: hi.input_control_point_count,
                    hs_max_object_threads_per_threadgroup: hi.max_object_threads_per_patch,
                    hs_max_tessellation_factor: hi.max_tessellation_factor,
                    gs_instance_count: gs_instances,
                })
            } else {
                let g = gs.as_ref().unwrap();
                let gi = g.gs.ok_or("no geometry shader reflection")?;
                set_int(&k, "vertex_shader_output_size_fc", vs.vs_output_size as i32);
                let mesh = function(&g.lib, &g.entry, Some(&k))?;
                unsafe { d.setMeshFunction(Some(&mesh)) };
                d.setObjectLinkedFunctions(Some(&linked(&[&stage_in])));
                Emu::Geometry(crate::gsemu::GeometryConfig {
                    gs_vertex_size_in_bytes: vs.vs_output_size,
                    gs_max_input_primitives_per_mesh_threadgroup: gi.max_input_primitives_per_mesh_threadgroup,
                    gs_instance_count: gi.instance_count.max(1),
                })
            };
            set_attachments!(&d, p, blend, rts, dual, renderable, depth_fmt, atoc);
            // SO after an application GS with no rasterized stream (or another than 0): the GS
            // still emits to the rasterizer, so turn rasterization off.
            if so_state.as_ref().is_some_and(|(s, _)| s.app_gs.is_some()) && p.so_rasterized_stream != 0 {
                d.setRasterizationEnabled(false);
            }
            let d = VariantDesc::Mesh(d);
            let state = render_state(device, &d, key, "mesh pipeline")?;
            dump("mesh");
            if crate::env_flags::trace() {
                eprintln!("m4dx: emulated pipeline {emu:?}");
            }
            (state, Some(emu), want_variants.then_some(d))
        } else {
            let d = MTLRenderPipelineDescriptor::new();
            let vfn = vs.lib.newFunctionWithName(&NSString::from_str(&vs.entry)).ok_or("vertex entry point missing")?;
            d.setVertexFunction(Some(&vfn));
            if let Some(ps) = &ps {
                let f = ps.lib.newFunctionWithName(&NSString::from_str(&ps.entry)).ok_or("fragment entry point missing")?;
                d.setFragmentFunction(Some(&f));
            }

            // Vertex fetch: match D3D12 input elements to MSC's reflected attribute indices by name.
            if let Some(attrs) = state["vertex_inputs"].as_array() {
                let vd = MTLVertexDescriptor::new();
                let vs_inputs = crate::sig::parse(vs_code, crate::sig::Kind::Input).unwrap_or_default();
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
                    // D3D12 doesn't check the format's type against the shader's; Metal does.
                    let ty = vs_inputs.iter().find(|s| format!("{}{}", s.name, s.index).eq_ignore_ascii_case(name)).map(|s| s.component_type);
                    let fmt = ty.map_or(fmt, |t| retype_vertex_format(fmt, t));
                    let buffer = VERTEX_BUFFER_BASE + e.slot as usize;
                    vb_slots |= 1 << e.slot;
                    let att = unsafe { vd.attributes().objectAtIndexedSubscript(STAGE_IN_ATTRIBUTE_BASE + index) };
                    att.setFormat(fmt);
                    unsafe {
                        att.setOffset(e.offset as _);
                        att.setBufferIndex(buffer);
                    }
                    let layout = unsafe { vd.layouts().objectAtIndexedSubscript(buffer) };
                    unsafe { layout.setStride(MTLBufferLayoutStrideDynamic) };
                    if e.per_instance != 0 {
                        // D3D12 step rate 0: every instance reads element StartInstanceLocation, direct
                        // or indirect. Metal's per-instance element is baseInstance + instance / rate,
                        // so a huge rate gives exactly that (its constant step ignores baseInstance).
                        layout.setStepFunction(MTLVertexStepFunction::PerInstance);
                        unsafe { layout.setStepRate(if e.step_rate == 0 { u32::MAX as _ } else { e.step_rate as _ }) };
                    }
                }
                d.setVertexDescriptor(Some(&vd));
            }
            set_attachments!(&d, p, blend, rts, dual, renderable, depth_fmt, atoc);
            unsafe {
                d.setInputPrimitiveTopology(match p.topology_type {
                    1 => MTLPrimitiveTopologyClass::Point,
                    2 => MTLPrimitiveTopologyClass::Line,
                    3 => MTLPrimitiveTopologyClass::Triangle,
                    _ => MTLPrimitiveTopologyClass::Unspecified,
                })
            };
            let d = VariantDesc::Render(d);
            let state = render_state(device, &d, key, "pipeline")?;
            dump("render");
            (state, None, want_variants.then_some(d))
        };

        let ds_states = || depth_stencil_states(device, p);
        // Also with DSVFormat UNKNOWN and every test off: a DSV may be bound all the same, and the encoder
        // would keep the previous draw's depth-stencil state (its tests and writes). With a test on, the
        // variants carry the states for draws with a DSV; without one there is nothing to test.
        let depth_stencil = if want_variants { [None, None, None, None] } else { ds_states() };
        let depth_variants = vdesc.map(|desc| Box::new(DepthVariants { depth_stencil: ds_states(), cache: std::sync::Mutex::new((desc, Vec::new())), key }));

        Ok(Pipeline {
            device: device.clone(),
            state,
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
            vb_slots,
            skip,
            rt_formats: std::array::from_fn(|i| if i < p.rt_count as usize { p.rt_formats[i] } else { 0 }),
            sample_count: p.sample_count.max(1),
            emu,
            so: so_state,
            depth_variants,
            strip_cut: p.strip_cut,
            geo_reads,
            writes_uavs,
            geo_writes_uavs,
            geo_uav_access,
            uav_access,
            rr_geo,
            rtc_ps,
            shader_hashes: if crate::passlog::on() || crate::faultlog::on() { [shader_hash(vs_code), shader_hash(ps_code)] } else { [0, 0] },
        })
    }
}

pub fn cstr_pub(b: &[core::ffi::c_char]) -> &str {
    cstr(b)
}

fn cstr(b: &[core::ffi::c_char]) -> &str {
    let bytes = unsafe { std::slice::from_raw_parts(b.as_ptr() as *const u8, b.len()) };
    let n = bytes.iter().position(|&c| c == 0).unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..n]).unwrap_or("")
}

/// A compute pipeline state (CS through MSC).
pub struct ComputePipeline {
    /// Its release waits for the GPU there (Device::release_after_gpu).
    pub device: Arc<Device>,
    /// Ready at creation, or still compiling with M4DX_PSO_DEFER (pso_defer.rs; `get` waits).
    pub state: crate::pso_defer::Lazy<ProtocolObject<dyn MTLComputePipelineState>>,
    pub tg_size: MTLSize,
    pub rootsig: Option<Arc<RootSig>>,
    pub hash: u64,
    pub skip: bool,
    /// M4DX_UAV_RESOURCE / M4DX_DISPATCH_OVERLAP: the UAVs it may access, and the SRVs.
    pub uav: crate::uavres::UavUse,
    pub srv: crate::uavres::UavUse,
}

impl ComputePipeline {
    pub fn create(device: &Arc<Device>, p: &wire::m4dx_pipeline_create_compute_params, rootsig: Option<Arc<RootSig>>) -> Result<ComputePipeline, String> {
        let code: &[u8] = slice(p.cs, p.cs_size as u32);
        if code.is_empty() {
            return Err("no compute shader".into());
        }
        if let Some(rs) = &rootsig {
            rs.src.check_bindings(code)?;
        }
        let cs = convert(device, code, rootsig.as_deref(), 0, false)?;
        let f = cs.lib.newFunctionWithName(&NSString::from_str(&cs.entry)).ok_or("compute entry point missing")?;
        let key = crate::pso_cache::enabled().then(|| crate::pso_cache::key_start(&device.mtl).field(b"compute").field(&cs.id.to_le_bytes()).field(&cs.hash.to_le_bytes()).finish());
        // M4DX_MSC_DUMP: the same key with the conversion variant for the converted code (msc_dump.rs).
        let dump = crate::msc_dump::on().then(|| {
            let ident = crate::pso_cache::key_start(&device.mtl).field(b"compute").field(&(cs.variant as u128).to_le_bytes()).field(&cs.hash.to_le_bytes()).finish();
            (ident, crate::msc_dump::stages(&[(cs.hash, cs.variant)]))
        });
        let make = move |dev: &ProtocolObject<dyn MTLDevice>, f: &ProtocolObject<dyn MTLFunction>| {
            let r = match key {
                Some(key) => crate::pso_cache::compute(dev, f, key),
                None => crate::stats::timed(crate::stats::MTL_PIPELINE, || crate::pso_cache::compile(|| dev.newComputePipelineStateWithFunction_error(f))),
            }
            .map_err(|e| format!("compute pipeline: {e:?}"));
            if let (Some((ident, st)), Ok(p)) = (&dump, &r) {
                crate::msc_dump::compute(key, *ident, st, p);
            }
            r
        };
        let state = if crate::pso_defer::enabled() {
            let job = crate::pso_defer::SendBox((Mtl(device.mtl.0.clone()), f));
            crate::pso_defer::Lazy::defer(
                "compute",
                Box::new(move || {
                    let job = job;
                    make(&job.0.0, &job.0.1)
                }),
            )
        } else {
            crate::pso_defer::Lazy::ready(make(&device.mtl, &f)?)
        };
        let [x, y, z] = cs.tg_size;
        let uav = RootSig::uav_use(rootsig.as_deref(), &[(code, None)], false);
        let srv = if crate::uavres::enabled() { RootSig::srv_use(rootsig.as_deref(), &[(code, None)]) } else { Default::default() };
        Ok(ComputePipeline {
            device: device.clone(),
            state,
            tg_size: MTLSize { width: x.max(1) as _, height: y.max(1) as _, depth: z.max(1) as _ },
            rootsig,
            hash: cs.hash,
            skip: skipped(cs.hash),
            uav,
            srv,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DSVFormat UNKNOWN with every test off still sets a state (always pass, write nothing): a DSV may be bound, and the
    /// encoder keeps the last draw's state otherwise (`depth_off_on_the_gpu`). Creates Metal objects, runs nothing on the GPU.
    #[test]
    fn depth_off_is_a_state() {
        let Some(device) = Device::create() else { return eprintln!("no Metal device") };
        let mut p: wire::m4dx_pipeline_create_graphics_params = unsafe { std::mem::zeroed() };
        assert!(depth_stencil_states(&device, &p).iter().all(|s| s.is_some()));
        p.depth_enable = 1;
        p.depth_write = 1;
        assert!(depth_stencil_states(&device, &p).iter().all(|s| s.is_some()));
    }

    /// `Pipeline::create` with DSVFormat UNKNOWN and every test off gives the pipeline a depth-stencil state. No GPU work;
    /// skipped without dxcompiler or MSC.
    #[test]
    fn depth_off_pipeline_has_a_state() {
        let Some(device) = Device::create().map(Arc::new) else { return eprintln!("no Metal device") };
        let vs = match crate::dxc::compile("float4 main(uint i : SV_VertexID) : SV_Position { return float4(i, 0, 0, 1); }", "vs_6_0") {
            Ok(v) if crate::msc::get().is_ok() => v,
            Ok(_) => return eprintln!("skip: no MSC"),
            Err(e) => return eprintln!("skip: {e}"),
        };
        let mut p: wire::m4dx_pipeline_create_graphics_params = unsafe { std::mem::zeroed() };
        (p.vs, p.vs_size, p.topology_type) = (vs.as_ptr() as u64, vs.len() as u64, 3);
        (p.rt_count, p.rt_formats[0], p.blend[0].write_mask, p.sample_count, p.sample_mask) = (1, 28, 15, 1, u32::MAX);
        let pipe = Pipeline::create(&device, &p, None).expect("pipeline");
        assert!(pipe.depth_stencil.iter().all(|s| s.is_some()), "the encoder would keep the last draw's depth state");
    }

    /// Two draws in one pass with a depth attachment: near with depth testing and writes, then far with a pipeline whose
    /// DSVFormat is UNKNOWN and tests are off. The second must cover the first. `state` false: as before the fix, nothing set.
    ///   cargo test --release --lib depth_off_on_the_gpu -- --ignored --nocapture
    #[test]
    #[ignore = "commits GPU work"]
    fn depth_off_on_the_gpu() {
        const SRC: &str = "#include <metal_stdlib>
            using namespace metal;
            struct V { float4 p [[position]]; float c [[flat]]; };
            vertex V vs(uint i [[vertex_id]], uint n [[instance_id]]) { return { float4(i == 1 ? 3 : -1, i == 2 ? 3 : -1, n ? 0.9 : 0.5, 1), float(n) }; }
            fragment float4 ps(V v [[stage_in]]) { return float4(v.c, 0, 0, 1); }";
        let Some(device) = Device::create() else { return eprintln!("no Metal device") };
        let dev = &device.mtl;
        let lib = dev.newLibraryWithSource_options_error(&NSString::from_str(SRC), None).expect("shaders");
        let pso = |depth: MTLPixelFormat| {
            let d = MTLRenderPipelineDescriptor::new();
            d.setVertexFunction(lib.newFunctionWithName(&NSString::from_str("vs")).as_deref());
            d.setFragmentFunction(lib.newFunctionWithName(&NSString::from_str("ps")).as_deref());
            unsafe { d.colorAttachments().objectAtIndexedSubscript(0) }.setPixelFormat(MTLPixelFormat::RGBA8Unorm);
            d.setDepthAttachmentPixelFormat(depth);
            dev.newRenderPipelineStateWithDescriptor_error(&d).expect("pipeline")
        };
        let (with_depth, without) = (pso(MTLPixelFormat::Depth32Float), pso(MTLPixelFormat::Invalid));
        let tex = |f: MTLPixelFormat, m: MTLStorageMode| {
            let d = unsafe { MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(f, 64, 64, false) };
            d.setUsage(MTLTextureUsage::RenderTarget);
            d.setStorageMode(m);
            dev.newTextureWithDescriptor(&d).expect("texture")
        };
        let mut p: wire::m4dx_pipeline_create_graphics_params = unsafe { std::mem::zeroed() };
        let off = depth_stencil_states(&device, &p);
        (p.depth_enable, p.depth_write, p.depth_func) = (1, 1, 2);
        let on = depth_stencil_states(&device, &p);
        let queue = dev.newCommandQueue().expect("queue");
        let run = |state: bool| {
            let (colour, depth) = (tex(MTLPixelFormat::RGBA8Unorm, MTLStorageMode::Shared), tex(MTLPixelFormat::Depth32Float, MTLStorageMode::Private));
            let rp = MTLRenderPassDescriptor::new();
            let c = unsafe { rp.colorAttachments().objectAtIndexedSubscript(0) };
            c.setTexture(Some(&colour));
            c.setLoadAction(MTLLoadAction::Clear);
            c.setStoreAction(MTLStoreAction::Store);
            let d = rp.depthAttachment();
            d.setTexture(Some(&depth));
            d.setLoadAction(MTLLoadAction::Clear);
            d.setClearDepth(1.0);
            let cb = queue.commandBuffer().expect("command buffer");
            let e = cb.renderCommandEncoderWithDescriptor(&rp).expect("encoder");
            for n in 0..2 {
                e.setRenderPipelineState(if n == 0 { &with_depth } else { &without });
                if n == 0 || state {
                    e.setDepthStencilState(if n == 0 { &on } else { &off }[0].as_deref());
                }
                unsafe { e.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(MTLPrimitiveType::Triangle, 0, 3, 1, n) };
            }
            e.endEncoding();
            cb.commit();
            cb.waitUntilCompleted();
            let mut px = [0u8; 4];
            let r = MTLRegion { origin: MTLOrigin { x: 32, y: 32, z: 0 }, size: MTLSize { width: 1, height: 1, depth: 1 } };
            unsafe { colour.getBytes_bytesPerRow_fromRegion_mipmapLevel(std::ptr::NonNull::from(&mut px).cast(), 256, r, 0) };
            px[0] == 255
        };
        let (without_state, with_state) = (run(false), run(true));
        eprintln!("second draw visible: without a state {without_state}, with it {with_state}");
        assert!(with_state);
    }
}
