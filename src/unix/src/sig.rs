// SPDX-License-Identifier: LGPL-3.0-or-later
//! Shader signatures (the ISGN/OSGN/PCSG parts of DXBC and DXIL containers) and D3D12's
//! stage-interface validation: a graphics PSO whose stages don't link fails with E_INVALIDARG.
//!
//! The linkage rules follow vkd3d-proton's `vkd3d_validate_shader_io_signatures` and
//! `vkd3d_shader_semantic_is_generated_for_stage` (libs/vkd3d/state.c, LGPL-2.1-or-later,
//! Copyright the vkd3d-proton authors), which were derived from native D3D12 behaviour
//! (vkd3d-proton tests/d3d12_pso.c test_shader_io_mismatch).

/// One signature element.
#[derive(Clone, Debug)]
pub struct Element {
    pub name: String,
    pub index: u32,
    /// D3D_NAME (0 = none / user semantic).
    pub sysval: u32,
    /// D3D_REGISTER_COMPONENT_TYPE: 1 uint, 2 int, 3 float.
    pub component_type: u32,
    pub register: u32,
    pub mask: u8,
    pub stream: u32,
    /// D3D_MIN_PRECISION (only in the *SG1 parts of DXIL; 0 otherwise).
    pub min_precision: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Input,
    Output,
    PatchConstant,
}

/// The signature of `kind` in a DXBC/DXIL container; None if the container has none.
pub fn parse(container: &[u8], kind: Kind) -> Option<Vec<Element>> {
    let rd = |o: usize| -> Option<u32> { container.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())) };
    if container.get(0..4)? != b"DXBC" {
        return None;
    }
    let parts = rd(28)? as usize;
    for i in 0..parts {
        let off = rd(32 + 4 * i)? as usize;
        let tag = container.get(off..off + 4)?;
        // (element size, leading stream field, trailing min-precision field)
        let layout = match (kind, tag) {
            (Kind::Input, b"ISGN") | (Kind::Output, b"OSGN") | (Kind::PatchConstant, b"PCSG") => (24, false, false),
            (Kind::Output, b"OSG5") => (28, true, false),
            (Kind::Input, b"ISG1") | (Kind::Output, b"OSG1") | (Kind::PatchConstant, b"PSG1") => (32, true, true),
            _ => continue,
        };
        let (size, has_stream, has_minprec) = layout;
        let data = off + 8;
        let count = rd(data)? as usize;
        let first = data + rd(data + 4)? as usize;
        let mut v = Vec::with_capacity(count);
        for e in 0..count {
            let base = first + e * size;
            let (stream, o) = if has_stream { (rd(base)?, base + 4) } else { (0, base) };
            let name_off = data + rd(o)? as usize;
            let end = container.get(name_off..)?.iter().position(|&c| c == 0)?;
            v.push(Element {
                name: String::from_utf8_lossy(&container[name_off..name_off + end]).into_owned(),
                index: rd(o + 4)?,
                sysval: rd(o + 8)?,
                component_type: rd(o + 12)?,
                register: rd(o + 16)?,
                mask: *container.get(o + 20)?,
                stream,
                min_precision: if has_minprec { rd(o + 24)? } else { 0 },
            });
        }
        return Some(v);
    }
    None
}

/// Whether a pixel shader's output signature has SV_Coverage (DXBC oMask / DXIL SV_Coverage).
pub fn exports_coverage(ps: &[u8]) -> bool {
    parse(ps, Kind::Output).is_some_and(|o| o.iter().any(|e| e.name.eq_ignore_ascii_case("SV_Coverage")))
}

/// Whether a pixel shader's input signature has SV_CullDistance (D3D_NAME_CULL_DISTANCE = 3).
pub fn reads_cull_distance(ps: &[u8]) -> bool {
    parse(ps, Kind::Input).is_some_and(|i| i.iter().any(|e| e.sysval == 3 || e.name.eq_ignore_ascii_case("SV_CullDistance")))
}

/// Whether a VS/DS/GS output signature has SV_CullDistance (D3D_NAME_CULL_DISTANCE = 3).
pub fn writes_cull_distance(code: &[u8]) -> bool {
    parse(code, Kind::Output).is_some_and(|o| o.iter().any(|e| e.sysval == 3 || e.name.eq_ignore_ascii_case("SV_CullDistance")))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stage {
    Vertex,
    Hull,
    Domain,
    Geometry,
    Pixel,
}

/// Whether the system value `sv` (D3D_NAME) of an input of `curr` may come from the fixed
/// function instead of the previous stage.
fn generated_for_stage(sv: u32, prev: Option<Stage>, curr: Stage) -> bool {
    match sv {
        6 | 8 => curr == Stage::Vertex,       // VERTEX_ID, INSTANCE_ID
        7 => match curr {                       // PRIMITIVE_ID
            Stage::Hull | Stage::Domain | Stage::Geometry => true,
            Stage::Pixel => prev != Some(Stage::Geometry),
            Stage::Vertex => false,
        },
        9 | 10 | 23 | 24 => curr == Stage::Pixel, // IS_FRONT_FACE, SAMPLE_INDEX, BARYCENTRICS, SHADING_RATE
        _ => false,
    }
}

fn find<'a>(sig: &'a [Element], name: &str, index: u32, stream: u32) -> Option<&'a Element> {
    sig.iter().find(|e| e.name.eq_ignore_ascii_case(name) && e.index == index && e.stream == stream)
}

/// Checks that `input` (of stage `curr`) links with `output` (of stage `prev`).
pub fn check_link(prev: Option<Stage>, output: &[Element], curr: Stage, input: &[Element]) -> Result<(), String> {
    for i in input {
        let Some(o) = find(output, &i.name, i.index, i.stream) else {
            if generated_for_stage(i.sysval, prev, curr) {
                continue;
            }
            return Err(format!("{curr:?} input {}{} has no {prev:?} output", i.name, i.index));
        };
        let mut bad = i.register != o.register || i.component_type != o.component_type || i.min_precision != o.min_precision;
        bad |= if curr == Stage::Domain {
            // Tessellation: the components must match exactly.
            i.mask & 0xf != o.mask & 0xf
        } else {
            // A subset of the components is fine; components the previous stage doesn't write aren't.
            i.mask & !o.mask & 0xf != 0
        };
        if bad {
            return Err(format!(
                "{curr:?} input {}{} (reg {}, mask {:#x}) doesn't match the {prev:?} output (reg {}, mask {:#x})",
                i.name, i.index, i.register, i.mask & 0xf, o.register, o.mask & 0xf
            ));
        }
    }
    // The domain shader must consume every hull shader output, tessellation factors included.
    if curr == Stage::Domain {
        if let Some(o) = output.iter().find(|o| find(input, &o.name, o.index, o.stream).is_none()) {
            return Err(format!("hull shader output {}{} not consumed by the domain shader", o.name, o.index));
        }
    }
    Ok(())
}

/// D3D12's interface validation of a graphics pipeline's stages (VS, HS, DS, GS, PS; empty =
/// absent). Signatures a container lacks are treated as empty.
pub fn check_pipeline(vs: &[u8], hs: &[u8], ds: &[u8], gs: &[u8], ps: &[u8]) -> Result<(), String> {
    let stages = [(Stage::Vertex, vs), (Stage::Hull, hs), (Stage::Domain, ds), (Stage::Geometry, gs), (Stage::Pixel, ps)];
    let mut prev: Option<(Stage, Vec<Element>)> = None;
    let mut pc_out: Vec<Element> = Vec::new();
    for (stage, code) in stages {
        if code.is_empty() {
            continue;
        }
        if stage == Stage::Hull {
            pc_out = parse(code, Kind::PatchConstant).unwrap_or_default();
        }
        if stage == Stage::Domain {
            let pc_in = parse(code, Kind::PatchConstant).unwrap_or_default();
            check_link(Some(Stage::Hull), &pc_out, stage, &pc_in)?;
        }
        if let Some((p, out)) = &prev {
            let input = parse(code, Kind::Input).unwrap_or_default();
            check_link(Some(*p), out, stage, &input)?;
        }
        if stage != Stage::Pixel {
            prev = Some((stage, parse(code, Kind::Output).unwrap_or_default()));
        }
    }
    Ok(())
}

/// Register class of a resource binding.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Class {
    Srv,
    Uav,
    Cbv,
    Sampler,
}

/// A resource binding of a DXIL shader: registers `lower..=upper` of `space` (upper = u32::MAX for
/// unsized arrays).
#[derive(Clone, Copy, Debug)]
pub struct Binding {
    pub class: Class,
    pub space: u32,
    pub lower: u32,
    pub upper: u32,
}

/// The tessellator's output primitive of a hull shader as a D3D12_PRIMITIVE_TOPOLOGY_TYPE (1 point,
/// 2 line, 3 triangle), from the HS info in its PSV0 part; DXBC is converted to DXIL first.
pub fn tess_output_primitive(hs: &[u8]) -> Option<u32> {
    let converted;
    let mut container = hs;
    if !has_part(hs, b"PSV0") {
        converted = crate::dxilconv::convert(hs).ok()?;
        container = &converted;
    }
    let rd = |o: usize| -> Option<u32> { container.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())) };
    let parts = rd(28)? as usize;
    for i in 0..parts {
        let off = rd(32 + 4 * i)? as usize;
        if container.get(off..off + 4)? != b"PSV0" {
            continue;
        }
        // PSVRuntimeInfo0 starts with the HS union: input and output control points, domain,
        // output primitive (DXIL TessellatorOutputPrimitive: 1 point, 2 line, 3/4 triangle cw/ccw).
        if rd(off + 8)? < 16 {
            return None;
        }
        return match rd(off + 12 + 12)? {
            1 => Some(1),
            2 => Some(2),
            3 | 4 => Some(3),
            _ => None,
        };
    }
    None
}

fn has_part(container: &[u8], tag: &[u8; 4]) -> bool {
    let rd = |o: usize| -> Option<u32> { container.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())) };
    let Some(parts) = rd(28) else { return false };
    (0..parts as usize).any(|i| rd(32 + 4 * i).and_then(|off| container.get(off as usize..off as usize + 4)) == Some(&tag[..]))
}

/// Whether a shader may read or write shader resources (SRVs, UAVs) whose D3D12 state a barrier
/// changes: it declares an SRV or UAV binding, or indexes the resource descriptor heap directly
/// (SM 6.6, SFI0 feature bit). Unknown (DXBC, no PSV0) counts as yes. CBVs don't count: constant
/// buffers are read in VERTEX_AND_CONSTANT_BUFFER, whose barriers aren't narrowed.
pub fn reads_resources(container: &[u8]) -> bool {
    if container.is_empty() {
        return false;
    }
    let rd = |o: usize| -> Option<u32> { container.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())) };
    // D3D_SHADER_REQUIRES_RESOURCE_DESCRIPTOR_HEAP_INDEXING
    let heap_indexing = (|| {
        let parts = rd(28)? as usize;
        for i in 0..parts {
            let off = rd(32 + 4 * i)? as usize;
            if container.get(off..off + 4)? == b"SFI0" {
                return Some(rd(off + 8)? & 0x0200_0000 != 0);
            }
        }
        Some(false)
    })();
    match (bindings(container), heap_indexing) {
        (Some(b), Some(false)) => b.iter().any(|b| matches!(b.class, Class::Srv | Class::Uav)),
        _ => true,
    }
}

/// The shader writes UAVs: it may access them (`accesses_uavs`) and its DXIL calls an op that writes
/// one (a store, atomic, counter update or sampler-feedback write; dxil_scan). With M4DX_UAV_SCAN=0,
/// or when the bitcode can't be read, any UAV it may access counts as written.
pub fn writes_uavs(container: &[u8]) -> bool {
    if !accesses_uavs(container) {
        return false;
    }
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *OFF.get_or_init(|| std::env::var("M4DX_UAV_SCAN").is_ok_and(|v| v == "0")) {
        return true;
    }
    crate::dxil_scan::writes_uavs(container).unwrap_or(true)
}

/// The shader may read or write UAVs: it declares a UAV binding or indexes the resource descriptor
/// heap directly. Unknown (DXBC, no PSV0) counts as yes.
pub fn accesses_uavs(container: &[u8]) -> bool {
    if container.is_empty() {
        return false;
    }
    let rd = |o: usize| -> Option<u32> { container.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())) };
    let heap_indexing = (|| {
        let parts = rd(28)? as usize;
        for i in 0..parts {
            let off = rd(32 + 4 * i)? as usize;
            if container.get(off..off + 4)? == b"SFI0" {
                return Some(rd(off + 8)? & 0x0200_0000 != 0);
            }
        }
        Some(false)
    })();
    match (bindings(container), heap_indexing) {
        (Some(b), Some(false)) => b.iter().any(|b| matches!(b.class, Class::Uav)),
        _ => true,
    }
}

/// The UAV bindings of a shader that accesses UAVs only through declared bindings (M4DX_UAV_RESOURCE);
/// None when it indexes the resource descriptor heap or its bindings are unknown (DXBC).
pub fn uav_bindings(container: &[u8]) -> Option<Vec<Binding>> {
    class_bindings(container, Class::Uav)
}

/// `uav_bindings` for another register class.
pub fn class_bindings(container: &[u8], class: Class) -> Option<Vec<Binding>> {
    let rd = |o: usize| -> Option<u32> { container.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())) };
    let parts = rd(28)? as usize;
    for i in 0..parts {
        let off = rd(32 + 4 * i)? as usize;
        if container.get(off..off + 4)? == b"SFI0" && rd(off + 8)? & 0x0200_0000 != 0 {
            return None;
        }
    }
    Some(bindings(container)?.into_iter().filter(|b| b.class == class).collect())
}

/// The resource bindings of a DXIL container, from its PSV0 part (pipeline state validation
/// data); None without one (DXBC).
pub fn bindings(container: &[u8]) -> Option<Vec<Binding>> {
    let rd = |o: usize| -> Option<u32> { container.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())) };
    if container.get(0..4)? != b"DXBC" {
        return None;
    }
    let parts = rd(28)? as usize;
    for i in 0..parts {
        let off = rd(32 + 4 * i)? as usize;
        if container.get(off..off + 4)? != b"PSV0" {
            continue;
        }
        let mut o = off + 8;
        let info_size = rd(o)? as usize;
        o += 4 + info_size;
        let count = rd(o)? as usize;
        o += 4;
        let mut v = Vec::with_capacity(count);
        if count == 0 {
            return Some(v);
        }
        let size = rd(o)? as usize;
        o += 4;
        if size < 16 {
            return None;
        }
        for r in 0..count {
            let e = o + r * size;
            let class = match rd(e)? {
                1 => Class::Sampler,
                2 => Class::Cbv,
                3..=5 => Class::Srv,
                6..=9 => Class::Uav,
                _ => continue,
            };
            v.push(Binding { class, space: rd(e + 4)?, lower: rd(e + 8)?, upper: rd(e + 12)? });
        }
        return Some(v);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(name: &str, reg: u32, mask: u8, sysval: u32) -> Element {
        Element { name: name.into(), index: 0, sysval, component_type: 3, register: reg, mask, stream: 0, min_precision: 0 }
    }

    #[test]
    fn links() {
        let out = [e("SV_Position", 0, 0xf, 1), e("TEXCOORD", 1, 0x3, 0)];
        // A subset of components is fine; reading a component not written isn't.
        assert!(check_link(Some(Stage::Vertex), &out, Stage::Pixel, &[e("TEXCOORD", 1, 0x1, 0)]).is_ok());
        assert!(check_link(Some(Stage::Vertex), &out, Stage::Pixel, &[e("TEXCOORD", 1, 0x4, 0)]).is_err());
        // Register mismatch, missing semantic.
        assert!(check_link(Some(Stage::Vertex), &out, Stage::Pixel, &[e("TEXCOORD", 2, 0x1, 0)]).is_err());
        assert!(check_link(Some(Stage::Vertex), &out, Stage::Pixel, &[e("COLOR", 1, 0x1, 0)]).is_err());
        // SV_PrimitiveID in a PS: generated unless a GS precedes it.
        assert!(check_link(Some(Stage::Vertex), &out, Stage::Pixel, &[e("SV_PrimitiveID", 2, 0x1, 7)]).is_ok());
        assert!(check_link(Some(Stage::Geometry), &out, Stage::Pixel, &[e("SV_PrimitiveID", 2, 0x1, 7)]).is_err());
        // Tessellation: exact masks, and every HS output consumed.
        assert!(check_link(Some(Stage::Hull), &out, Stage::Domain, &[e("SV_Position", 0, 0xf, 1), e("TEXCOORD", 1, 0x1, 0)]).is_err());
        assert!(check_link(Some(Stage::Hull), &out, Stage::Domain, &[e("SV_Position", 0, 0xf, 1)]).is_err());
    }
}
