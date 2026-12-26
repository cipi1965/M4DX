// SPDX-License-Identifier: LGPL-3.0-or-later
//! Stream output (D3D12 SO), done by M4DX itself: Metal has no transform feedback and Metal Shader
//! Converter has no public SO support (research/gs-tess.md).
//!
//! An SO pipeline whose last pre-raster stage is a VS gets a generated pass-through geometry
//! shader (HLSL, compiled with dxcompiler, dxc.rs). It runs through MSC's GS emulation like any
//! GS, so primitives arrive assembled (index buffers applied, strips split). For each input
//! primitive it stores the declared SO entries of its vertices at
//!   filled_size + (SV_PrimitiveID * vertices_per_primitive + i) * stride
//! (instanced draws take the primitive's slot from an atomic counter instead: queue.rs emu_draw)
//! of each SO buffer when the whole primitive fits, and re-emits the primitive if stream 0 is
//! rasterized. The SO buffers, their BufferFilledSize locations and an info buffer (sizes) are
//! extra root UAVs in a private register space (a derived root signature). After the draw, a
//! small kernel advances each BufferFilledSize by what was written.
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::*;

use crate::device::{Device, Mtl};
use crate::wire;

/// Register space of the generated shader's SO UAVs (outside what applications use).
pub const SPACE: u32 = 0x7fff_0000;
/// Extra root UAVs: SO buffers u0..u3, filled sizes u4..u7, info u8, index buffer u9, and the
/// staging buffer of an instrumented application GS u10 (sogs.rs).
pub const EXTRA_UAVS: u32 = 11;

/// The per-draw info buffer (u8), in u32 words: 0..3 SO buffer sizes; 4 zero (also the stand-in
/// for unbound filled sizes); 5 flags (INFO_*); 6 primitive-slot counter; 7 zero; 8 first index
/// of the draw in the u9 index buffer; 9 instance offset (INFO_INSTANCE_WORD).
pub const INFO_SIZE: u64 = 48;
/// Register (in SPACE) of the info buffer.
pub const INFO_REG: u32 = 8;
/// Info word added to SV_InstanceID by the VS of an SO-after-application-GS pipeline: such draws
/// are split per instance (queue.rs emu_draw, sogs.rs offset_instance_id).
pub const INFO_INSTANCE_WORD: u32 = 9;
/// Primitives take their slot from the counter (word 6) instead of SV_PrimitiveID, and the
/// filled-size update uses that count.
pub const INFO_ATOMIC_SLOTS: u32 = 1;
/// A strip draw with an index buffer: drop primitives containing the cut (all-ones) index.
pub const INFO_STRIP_CUT: u32 = 2;
/// The index buffer is 32-bit.
pub const INFO_INDEX_32: u32 = 4;

/// One element of a shader output signature.
#[derive(Clone, Debug)]
pub struct SigElement {
    pub name: String,
    pub index: u32,
    pub register: u32,
    /// D3D_REGISTER_COMPONENT_TYPE: 1 uint, 2 int, 3 float.
    pub component_type: u32,
    pub mask: u8,
    pub stream: u32,
}

/// The output signature (OSGN, OSG5 or OSG1 part) of a DXBC/DXIL container.
pub fn output_signature(container: &[u8]) -> Option<Vec<SigElement>> {
    let rd = |o: usize| -> Option<u32> { container.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())) };
    if container.get(0..4)? != b"DXBC" {
        return None;
    }
    let parts = rd(28)? as usize;
    for i in 0..parts {
        let off = rd(32 + 4 * i)? as usize;
        let tag = container.get(off..off + 4)?;
        let (elem_size, has_stream, has_minprec) = match tag {
            b"OSGN" => (24, false, false),
            b"OSG5" => (28, true, false),
            b"OSG1" => (32, true, true),
            _ => continue,
        };
        let data = off + 8;
        let count = rd(data)? as usize;
        let first = data + rd(data + 4)? as usize;
        let mut v = Vec::with_capacity(count);
        for e in 0..count {
            let base = first + e * elem_size;
            let mut o = base;
            let stream = if has_stream {
                o += 4;
                rd(base)?
            } else {
                0
            };
            let name_off = data + rd(o)? as usize;
            let index = rd(o + 4)?;
            let component_type = rd(o + 12)?;
            let register = rd(o + 16)?;
            let mask = *container.get(o + 20)?;
            let _ = has_minprec;
            let end = container.get(name_off..)?.iter().position(|&c| c == 0)?;
            let name = String::from_utf8_lossy(&container[name_off..name_off + end]).into_owned();
            v.push(SigElement { name, index, register, component_type, mask, stream });
        }
        return Some(v);
    }
    None
}

/// The stream-output part of a pipeline.
#[derive(Clone, Debug)]
pub struct SoState {
    pub strides: [u32; 4],
    /// Vertices per primitive of the generated GS's input (1 point, 2 line, 3 triangle).
    pub verts: u32,
    /// SO after an application GS: the instrumented GS's record layout (sogs.rs).
    pub app_gs: Option<AppGs>,
    /// Instanced draws go one instance at a time (queue.rs emu_draw), for instance order.
    pub split_instances: bool,
}

/// What so_gather needs to know about an instrumented application GS.
#[derive(Clone, Debug)]
pub struct AppGs {
    pub entries: Vec<crate::sogs::EntryLayout>,
    pub record_bytes: u32,
    /// Vertices per output primitive (1 point, 2 line strip, 3 triangle strip).
    pub verts: u32,
    /// Records one input primitive can append.
    pub max_records: u32,
}

/// HLSL of the pass-through GS for `sig` (the VS outputs), `topology_type` (1 point, 2 line,
/// 3 triangle), the SO declaration and strides. Returns None for declarations it can't express.
pub fn passthrough_gs(sig: &[SigElement], topology_type: u32, entries: &[wire::m4dx_so_entry], strides: &[u32; 4], rasterize: bool) -> Result<String, String> {
    let (n, prim, stream) = match topology_type {
        1 => (1, "point", "PointStream"),
        2 => (2, "line", "LineStream"),
        3 => (3, "triangle", "TriangleStream"),
        t => return Err(format!("stream output with topology type {t}")),
    };
    let mut s = String::new();
    s.push_str("struct V {\n");
    let mut members = Vec::new();
    for (i, e) in sig.iter().enumerate() {
        let m = e.mask as u32 & 0xf;
        let comps = if m == 0 { 1 } else { (32 - m.leading_zeros()) - m.trailing_zeros() };
        let ty = match e.component_type {
            1 => "uint",
            2 => "int",
            _ => "float",
        };
        let ty = if comps == 1 { ty.to_string() } else { format!("{ty}{comps}") };
        s.push_str(&format!("    {ty} m{i} : {}{};\n", e.name, e.index));
        members.push((e, comps, (e.mask as u32).trailing_zeros().min(8)));
    }
    s.push_str("};\n");
    for k in 0..4 {
        s.push_str(&format!("RWByteAddressBuffer so{k} : register(u{k}, space{SPACE});\n"));
    }
    for k in 0..4 {
        s.push_str(&format!("RWByteAddressBuffer filled{k} : register(u{}, space{SPACE});\n", 4 + k));
    }
    s.push_str(&format!("RWByteAddressBuffer info : register(u8, space{SPACE});\n"));
    s.push_str(&format!("RWByteAddressBuffer ib : register(u9, space{SPACE});\n"));
    s.push_str(&format!(
        "uint index_at(uint p, uint flags) {{\n    if (flags & {INFO_INDEX_32}) return ib.Load(p * 4);\n    uint w = ib.Load((p * 2) & ~3u);\n    return (p & 1) ? (w >> 16) : (w & 0xffff);\n}}\n"
    ));
    s.push_str(&format!("[maxvertexcount({n})]\nvoid main({prim} V v[{n}], uint pid : SV_PrimitiveID, inout {stream}<V> s) {{\n"));
    // Strip cuts: MSC's emulation assembles strips from the raw index range, so primitives
    // spanning a cut index are dropped here, and triangles after a cut get the winding of their
    // position in the new strip (swap the first two vertices when the parities differ).
    s.push_str(&format!("    V w[{n}];\n    for (uint j = 0; j < {n}; j++) w[j] = v[j];\n    uint flags = info.Load(20);\n"));
    if n > 1 {
        s.push_str(&format!(
            "    if (flags & {INFO_STRIP_CUT}) {{\n        uint first = info.Load(32), at = first + pid;\n        uint cut = (flags & {INFO_INDEX_32}) ? 0xffffffffu : 0xffffu;\n        for (uint j = 0; j < {n}; j++) if (index_at(at + j, flags) == cut) return;\n"
        ));
        if n == 3 {
            s.push_str(
                "        uint b = at;\n        while (b > first && index_at(b - 1, flags) != cut) b--;\n        if (((at - b) & 1) != (pid & 1)) { V t = w[0]; w[0] = w[1]; w[1] = t; }\n",
            );
        }
        s.push_str("    }\n");
    }
    // Instanced draws: SV_PrimitiveID restarts per instance, and dropped primitives leave holes,
    // so the slot comes from the counter (word 6); primitive order is then unspecified.
    s.push_str(&format!("    uint slot = pid;\n    if (flags & {INFO_ATOMIC_SLOTS}) info.InterlockedAdd(24, 1, slot);\n"));
    // Per output slot: base (filled size), size, and whether the whole primitive fits.
    let mut used = [false; 4];
    for e in entries.iter().filter(|e| e.stream == 0) {
        if (e.output_slot as usize) < 4 {
            used[e.output_slot as usize] = true;
        }
    }
    for k in 0..4 {
        if used[k] {
            let stride = strides[k];
            s.push_str(&format!(
                "    uint base{k} = filled{k}.Load(0) + slot * {n} * {stride}; bool fit{k} = base{k} + {n} * {stride} <= info.Load({});\n",
                k * 4
            ));
        }
    }
    s.push_str(&format!("    for (uint i = 0; i < {n}; i++) {{\n"));
    let mut offsets = [0u32; 4];
    for e in entries.iter().filter(|e| e.stream == 0) {
        let slot = e.output_slot as usize;
        if slot >= 4 {
            return Err(format!("SO output slot {slot}"));
        }
        let name = crate::pipeline::cstr_pub(&e.semantic);
        if !name.is_empty() {
            let Some((idx, (_, comps, first))) =
                members.iter().enumerate().find(|(_, (m, _, _))| m.name.eq_ignore_ascii_case(name) && m.index == e.semantic_index)
            else {
                return Err(format!("SO entry {name}{} not in the output signature", e.semantic_index));
            };
            let _ = first;
            for c in 0..e.component_count {
                let comp = e.start_component + c;
                let swz = if *comps == 1 { String::new() } else { format!(".{}", ["x", "y", "z", "w"][comp.min(3) as usize]) };
                s.push_str(&format!(
                    "        if (fit{slot}) so{slot}.Store(base{slot} + i * {} + {}, asuint(w[i].m{idx}{swz}));\n",
                    strides[slot],
                    offsets[slot] + 4 * c
                ));
            }
        }
        offsets[slot] += 4 * e.component_count;
    }
    if rasterize {
        s.push_str("        s.Append(w[i]);\n");
    } else {
        // Nothing is rasterized, but dxc's validator wants the outputs written: info word 7 is
        // always 0, so this never emits.
        s.push_str("        if (info.Load(28) != 0) s.Append(w[i]);\n");
    }
    s.push_str("    }\n}\n");
    Ok(s)
}

/// Kernel advancing BufferFilledSize after an SO draw: per slot, by the bytes of the primitives
/// that fit (D3D12 writes whole primitives only).
const UPDATE_SRC: &str = r#"#include <metal_stdlib>
using namespace metal;
struct SoUpdate { device uint *filled[4]; uint size[4]; uint stride[4]; uint prims; uint verts; uint mask; uint pad; device uint *info; device ulong *stats; };
kernel void so_update(constant SoUpdate &a [[buffer(0)]]) {
    // Counted slots (so.rs INFO_ATOMIC_SLOTS): the primitives the GS kept.
    uint prims = (a.info[5] & 1) ? a.info[6] : a.prims;
    uint written = prims;
    for (uint k = 0; k < 4; k++) {
        if (!(a.mask & (1u << k))) continue;
        uint base = a.filled[k][0];
        uint prim_bytes = a.verts * a.stride[k];
        uint fit = (prim_bytes == 0 || a.size[k] <= base) ? 0 : (a.size[k] - base) / prim_bytes;
        a.filled[k][0] = base + min(prims, fit) * prim_bytes;
        a.filled[k][1] = 0;
        written = min(written, fit);
    }
    // SO statistics (stream 0): primitives written to every buffer, and primitives produced.
    if (a.stats) {
        a.stats[0] += written;
        a.stats[1] += prims;
    }
}
// SO after an application GS (sogs.rs): sort the staged vertex records into D3D12 order,
// assemble strips into lists and write whole primitives.
struct SoGather {
    device uint *staging; device uint *filled[4]; device uint *so[4];
    uint size[4]; uint stride[4]; uint mask; uint rec_words; uint verts; uint n_entries;
    device ulong *stats; uint4 entries[64];
};
static bool rec_less(device const uint *rec, uint words, uint a, uint b) {
    device const uint *x = rec + a * words, *y = rec + b * words;
    for (uint i = 0; i < 3; i++) if (x[i] != y[i]) return x[i] < y[i];
    return (x[3] & 0x7fffffffu) < (y[3] & 0x7fffffffu);
}
kernel void so_gather(constant SoGather &a [[buffer(0)]]) {
    device uint *st = a.staging;
    uint cap = st[2];
    uint n = min(st[0], cap);
    uint rw = a.rec_words;
    device uint *rec = st + 4;
    device uint *idx = rec + (cap + 1) * rw;
    device uint *tmp = idx + cap;
    for (uint i = 0; i < n; i++) idx[i] = i;
    for (uint w = 1; w < n; w *= 2) {
        for (uint lo = 0; lo < n; lo += 2 * w) {
            uint mid = min(lo + w, n), hi = min(lo + 2 * w, n);
            uint i = lo, j = mid, k = lo;
            while (i < mid && j < hi) tmp[k++] = rec_less(rec, rw, idx[j], idx[i]) ? idx[j++] : idx[i++];
            while (i < mid) tmp[k++] = idx[i++];
            while (j < hi) tmp[k++] = idx[j++];
        }
        device uint *t = idx; idx = tmp; tmp = t;
    }
    uint base[4];
    for (uint k = 0; k < 4; k++) base[k] = (a.mask & (1u << k)) ? a.filled[k][0] : 0;
    uint win[3] = {0, 0, 0}, strip = 0, p0 = ~0u, p1 = ~0u, p2 = ~0u;
    uint written = 0, needed = 0;
    bool stop = false;
    for (uint r = 0; r < n; r++) {
        uint v = idx[r];
        device const uint *R = rec + v * rw;
        if (R[0] != p0 || R[1] != p1 || R[2] != p2) { strip = 0; p0 = R[0]; p1 = R[1]; p2 = R[2]; }
        if (R[3] >> 31) strip = 0;
        win[0] = win[1]; win[1] = win[2]; win[2] = v; strip++;
        if (strip < a.verts) continue;
        uint pv[3];
        if (a.verts == 1) { pv[0] = win[2]; }
        else if (a.verts == 2) { pv[0] = win[1]; pv[1] = win[2]; }
        else if ((strip - 3) & 1) { pv[0] = win[1]; pv[1] = win[0]; pv[2] = win[2]; }
        else { pv[0] = win[0]; pv[1] = win[1]; pv[2] = win[2]; }
        needed++;
        if (stop) continue;
        for (uint k = 0; k < 4; k++)
            if ((a.mask & (1u << k)) && base[k] + a.verts * a.stride[k] > a.size[k]) stop = true;
        if (stop) continue;
        for (uint vi = 0; vi < a.verts; vi++) {
            device const uint *D = rec + pv[vi] * rw + 4;
            for (uint e = 0; e < a.n_entries; e++) {
                uint4 E = a.entries[e];
                if (!(a.mask & (1u << E.x))) continue;
                device uint *dst = a.so[E.x] + (base[E.x] + vi * a.stride[E.x] + E.y) / 4;
                for (uint c = 0; c < E.w; c++) dst[c] = D[E.z + c];
            }
        }
        for (uint k = 0; k < 4; k++) if (a.mask & (1u << k)) base[k] += a.verts * a.stride[k];
        written++;
    }
    for (uint k = 0; k < 4; k++) {
        if (!(a.mask & (1u << k))) continue;
        a.filled[k][0] = base[k];
        a.filled[k][1] = 0;
    }
    if (a.stats) {
        a.stats[0] += written;
        a.stats[1] += needed;
    }
}
// EndQuery(SO_STATISTICS): the counters since BeginQuery's snapshot (in `dst`).
struct SoQueryEnd { device ulong *stats; device ulong *dst; };
kernel void so_query_end(constant SoQueryEnd &a [[buffer(0)]]) {
    a.dst[0] = a.stats[0] - a.dst[0];
    a.dst[1] = a.stats[1] - a.dst[1];
}
"#;

pub struct Kernels {
    update: Mtl<ProtocolObject<dyn MTLComputePipelineState>>,
    gather: Mtl<ProtocolObject<dyn MTLComputePipelineState>>,
    query_end: Mtl<ProtocolObject<dyn MTLComputePipelineState>>,
}
unsafe impl Send for Kernels {}
unsafe impl Sync for Kernels {}

impl Kernels {
    pub fn new(device: &Device) -> Result<Kernels, String> {
        let lib = device.mtl.newLibraryWithSource_options_error(&NSString::from_str(UPDATE_SRC), None).map_err(|e| format!("SO kernels: {e:?}"))?;
        let f = lib.newFunctionWithName(&NSString::from_str("so_update")).ok_or("so_update missing")?;
        let p = device.mtl.newComputePipelineStateWithFunction_error(&f).map_err(|e| format!("SO kernel pipeline: {e:?}"))?;
        let f = lib.newFunctionWithName(&NSString::from_str("so_query_end")).ok_or("so_query_end missing")?;
        let q = device.mtl.newComputePipelineStateWithFunction_error(&f).map_err(|e| format!("SO kernel pipeline: {e:?}"))?;
        let f = lib.newFunctionWithName(&NSString::from_str("so_gather")).ok_or("so_gather missing")?;
        let g = device.mtl.newComputePipelineStateWithFunction_error(&f).map_err(|e| format!("SO kernel pipeline: {e:?}"))?;
        Ok(Kernels { update: Mtl(p), gather: Mtl(g), query_end: Mtl(q) })
    }
    pub fn update(&self) -> &ProtocolObject<dyn MTLComputePipelineState> {
        &self.update
    }
    pub fn gather(&self) -> &ProtocolObject<dyn MTLComputePipelineState> {
        &self.gather
    }
    pub fn query_end(&self) -> &ProtocolObject<dyn MTLComputePipelineState> {
        &self.query_end
    }
}

/// Bytes of SoUpdate.
pub fn update_args(filled: [u64; 4], size: [u32; 4], stride: [u32; 4], prims: u32, verts: u32, mask: u32, info: u64, stats: u64) -> Vec<u8> {
    let mut a = Vec::with_capacity(96);
    for f in filled {
        a.extend_from_slice(&f.to_le_bytes());
    }
    for v in size.iter().chain(stride.iter()) {
        a.extend_from_slice(&v.to_le_bytes());
    }
    for v in [prims, verts, mask, 0] {
        a.extend_from_slice(&v.to_le_bytes());
    }
    a.extend_from_slice(&info.to_le_bytes());
    a.extend_from_slice(&stats.to_le_bytes());
    a.resize(96, 0);
    a
}

/// Bytes of SoGather (so_gather's arguments).
#[allow(clippy::too_many_arguments)]
pub fn gather_args(staging: u64, filled: [u64; 4], so: [u64; 4], size: [u32; 4], stride: [u32; 4], mask: u32, g: &AppGs, stats: u64) -> Vec<u8> {
    let mut a = Vec::with_capacity(128 + 64 * 16);
    a.extend_from_slice(&staging.to_le_bytes());
    for v in filled.iter().chain(so.iter()) {
        a.extend_from_slice(&v.to_le_bytes());
    }
    let n = g.entries.len().min(64) as u32;
    for v in size.iter().chain(stride.iter()).chain([mask, g.record_bytes / 4, g.verts, n].iter()) {
        a.extend_from_slice(&v.to_le_bytes());
    }
    a.extend_from_slice(&stats.to_le_bytes());
    debug_assert_eq!(a.len(), 128); // entries is a uint4 array: offset 128 in SoGather, no padding
    for e in g.entries.iter().take(64) {
        for v in [e.slot, e.offset, e.data, e.count] {
            a.extend_from_slice(&v.to_le_bytes());
        }
    }
    a.resize(128 + 64 * 16, 0);
    a
}

/// Input primitives an application GS runs on, adjacency and patch lists included.
pub fn gs_input_prims(topology: u32, count: u32) -> u32 {
    match topology {
        10 => count / 4,
        11 => count.saturating_sub(3),
        12 => count / 6,
        13 => count.saturating_sub(4) / 2,
        33..=64 => count / (topology - 32),
        t => primitive_count(t, count, 1),
    }
}

/// Primitives of a direct draw (D3D_PRIMITIVE_TOPOLOGY, vertex/index count, instances).
pub fn primitive_count(topology: u32, count: u32, instances: u32) -> u32 {
    let per = match topology {
        1 => count,
        2 => count / 2,
        3 => count.saturating_sub(1),
        4 => count / 3,
        5 => count.saturating_sub(2),
        _ => 0,
    };
    per * instances.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Offsets of SoGather in the MSL above: stats at 120, entries at 128, 64 entries.
    #[test]
    fn gather_args_match_so_gather() {
        let g = AppGs {
            entries: vec![crate::sogs::EntryLayout { slot: 1, offset: 4, data: 2, count: 3 }],
            record_bytes: 32,
            verts: 3,
            max_records: 3,
        };
        let a = gather_args(0x11, [0x20, 0x21, 0x22, 0x23], [0x30, 0x31, 0x32, 0x33], [64; 4], [16; 4], 5, &g, 0x44);
        let u32_at = |o: usize| u32::from_le_bytes(a[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(a[o..o + 8].try_into().unwrap());
        assert_eq!(a.len(), 128 + 64 * 16);
        assert_eq!((u64_at(0), u64_at(8), u64_at(40)), (0x11, 0x20, 0x30));
        assert_eq!((u32_at(72), u32_at(88)), (64, 16));
        assert_eq!((u32_at(104), u32_at(108), u32_at(112), u32_at(116)), (5, 8, 3, 1));
        assert_eq!(u64_at(120), 0x44);
        assert_eq!((u32_at(128), u32_at(132), u32_at(136), u32_at(140)), (1, 4, 2, 3));
    }


    #[test]
    fn generates_position_only_gs() {
        let sig = vec![SigElement { name: "SV_Position".into(), index: 0, register: 0, component_type: 3, mask: 0xf, stream: 0 }];
        let mut e: wire::m4dx_so_entry = unsafe { std::mem::zeroed() };
        for (i, b) in b"SV_Position".iter().enumerate() {
            e.semantic[i] = *b as _;
        }
        e.component_count = 4;
        let src = passthrough_gs(&sig, 3, &[e], &[16, 0, 0, 0], false).unwrap();
        assert!(src.contains("so0.Store(base0 + i * 16 + 12, asuint(w[i].m0.w))"));
        assert!(src.contains("info.Load(28)"));
        assert_eq!(primitive_count(4, 3, 1), 1);
        assert_eq!(primitive_count(5, 5, 2), 6);
    }
}
