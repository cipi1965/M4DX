// SPDX-License-Identifier: LGPL-3.0-or-later
//! `M4DX_GS_PASSTHRU` (default on since 2026-12-11, `=0` turns it off): graphics pipelines whose geometry shader only routes each triangle to a
//! render-target array slice are drawn without it. The slice index moves into the vertex shader
//! (SV_RenderTargetArrayIndex, Metal's vertex-stage `[[render_target_array_index]]`), so the pipeline is a
//! plain render pipeline instead of MSC's geometry emulation (object + mesh stages). On Apple GPUs without
//! hardware mesh shading (Apple8 and older) each emulated draw costs several compute kicks; UE4's
//! translucency lighting volume (`WriteToSliceMainVS` + `WriteToSliceMainGS`, Hellblade: 13 draws a frame)
//! is this pattern.
//!
//! Only shader model 4/5 bytecode (DXBC) is handled, and only when the pattern is proven:
//!
//! - GS: triangle input, triangle-strip output on stream 0, no resources, constants, temps, instancing or
//!   flow control. The body is three groups of `mov o[r].m, v[k][r].m` (same register, same lanes, no
//!   modifiers, no saturate) each ending in an emit, the k-th group copying every output element from input
//!   vertex k. The one exception is the SV_RenderTargetArrayIndex element, which may come from any vertex
//!   (but from the same register and lane: the VS output at that register becomes the index).
//! - Signatures: the VS output signature equals the GS input one; each GS output element has a VS element
//!   at the same register and mask with the same component type, and the same system value except the
//!   array index (a user semantic in the VS).
//! - VS: the value written to the index lane is the same for every vertex of a draw instance, so equal
//!   across each triangle (D3D takes the index per primitive; whichever vertex it is read from, the value
//!   is the same). Proven by a forward pass over the VS without flow control: values derived only from
//!   SV_InstanceID, immediates and constant-buffer reads (with such indices) are instance-uniform.
//!
//! Anything else keeps the emulation. The rewritten VS: its output signature takes the GS output's
//! semantics, and the declaration of the index register becomes `dcl_output_siv ..., rendertarget_array_index`.
//!
//! The opcode and operand encodings are those of the public D3D11 tokenized program format
//! (d3d11tokenizedprogramformat.hpp, Windows SDK), written here from the format's documentation; no code was
//! copied.
use crate::sig::{Element, Kind};

/// On unless `M4DX_GS_PASSTHRU=0` (default on since 2026-12-11).
pub fn enabled() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_GS_PASSTHRU").map_or(true, |v| v.trim() != "0"))
}

/// D3D_NAME_RENDER_TARGET_ARRAY_INDEX (also the tokenized format's name for it).
const NAME_RTAI: u32 = 4;
/// D3D_NAME_INSTANCE_ID.
const NAME_INSTANCE_ID: u32 = 8;

mod op {
    pub const CUT: u32 = 9;
    pub const EMIT: u32 = 19;
    pub const EMITTHENCUT: u32 = 20;
    pub const CUSTOMDATA: u32 = 53;
    pub const MOV: u32 = 54;
    pub const NOP: u32 = 58;
    pub const RET: u32 = 62;
    pub const DCL_CONSTANT_BUFFER: u32 = 89;
    pub const DCL_GS_OUTPUT_PRIMITIVE_TOPOLOGY: u32 = 92;
    pub const DCL_GS_INPUT_PRIMITIVE: u32 = 93;
    pub const DCL_MAX_OUTPUT_VERTEX_COUNT: u32 = 94;
    pub const DCL_INPUT: u32 = 95;
    pub const DCL_INPUT_SGV: u32 = 96;
    pub const DCL_INPUT_SIV: u32 = 97;
    pub const DCL_INPUT_PS: u32 = 98;
    pub const DCL_OUTPUT: u32 = 101;
    pub const DCL_OUTPUT_SGV: u32 = 102;
    pub const DCL_OUTPUT_SIV: u32 = 103;
    pub const DCL_TEMPS: u32 = 104;
    pub const DCL_GLOBAL_FLAGS: u32 = 106;
    pub const EMIT_STREAM: u32 = 117;
    pub const CUT_STREAM: u32 = 118;
    pub const EMITTHENCUT_STREAM: u32 = 119;
    pub const DCL_STREAM: u32 = 143;

    /// Declarations: 88..=106, 143..=162 (SM5's), 206 (dcl_gs_instance_count).
    pub fn is_decl(o: u32) -> bool {
        (88..=106).contains(&o) || (143..=162).contains(&o) || o == 206
    }
    /// Flow control, subroutines, interface calls, discard, HS phases: the VS pass gives up on these.
    pub fn is_flow(o: u32) -> bool {
        matches!(o, 2..=8 | 10 | 13 | 18 | 21 | 22 | 23 | 31 | 44 | 48 | 63 | 76 | 113..=116 | 120)
    }
    /// One destination (the first operand), every other operand a source, no other side effect: add, and,
    /// div, dp2-4, eq, exp, frc, ftoi, ftou, ge, iadd, ieq, ige, ilt, imad, imax, imin, ine, ineg, ishl,
    /// ishr, itof, log, lt, mad, min, max, mov, movc, mul, ne, not, or, round_*, rsq, sqrt, ult, uge, umad,
    /// umax, umin, ushr, utof, xor, rcp, f32tof16, f16tof32, countbits, firstbit_*, ubfe, ibfe, bfi, bfrev.
    pub fn is_alu(o: u32) -> bool {
        matches!(
            o,
            0 | 1 | 14..=17 | 24..=30 | 32..=37 | 39..=43 | 47 | 49..=52 | 54..=57 | 59 | 60 | 64..=68 | 75 | 79 | 80 | 82..=87 | 129..=131 | 134..=141
        )
    }
}

mod ty {
    pub const TEMP: u32 = 0;
    pub const INPUT: u32 = 1;
    pub const OUTPUT: u32 = 2;
    pub const IMM32: u32 = 4;
    pub const IMM64: u32 = 5;
    pub const CONSTANT_BUFFER: u32 = 8;
    pub const IMMEDIATE_CONSTANT_BUFFER: u32 = 9;
    pub const NULL: u32 = 13;
    pub const STREAM: u32 = 16;
}

#[derive(Debug, Clone)]
struct Index {
    imm: u32,
    rel: Option<Box<Operand>>,
}

#[derive(Debug, Clone)]
struct Operand {
    ty: u32,
    /// 0, 1 or 4.
    comps: u32,
    /// Selection mode with 4 components: 0 mask, 1 swizzle, 2 select-1.
    mode: u32,
    /// The mask / swizzle / select bits (token bits 4..12).
    sel: u32,
    idx: Vec<Index>,
    /// A source modifier (neg/abs) or other extended-operand info.
    modified: bool,
}

impl Operand {
    /// The lanes the operand reads (a source) or writes (a destination), as a bit mask.
    fn lanes(&self) -> u8 {
        match (self.comps, self.mode) {
            (0, _) => 0,
            (1, _) => 1,
            (_, 0) => match self.sel & 0xf {
                0 => 0xf,
                m => m as u8,
            },
            (_, 1) => (0..4).fold(0, |m, c| m | 1 << ((self.sel >> (2 * c)) & 3)),
            (_, 2) => 1 << (self.sel & 3),
            _ => 0xf,
        }
    }
    /// The source lane read for destination lane `c` (4-component swizzle or select-1 operands).
    fn swizzle(&self, c: u32) -> Option<u32> {
        match (self.comps, self.mode) {
            (4, 1) => Some((self.sel >> (2 * c)) & 3),
            (4, 2) => Some(self.sel & 3),
            _ => None,
        }
    }
    /// The register of a one-index operand with an immediate index (temps, outputs, VS inputs).
    fn reg(&self) -> Option<u32> {
        match self.idx.as_slice() {
            [Index { imm, rel: None }] => Some(*imm),
            _ => None,
        }
    }
}

/// The token at `*i` (None past `end`), advancing `*i`.
fn rd(t: &[u32], i: &mut usize, end: usize) -> Option<u32> {
    let v = if *i < end { t.get(*i).copied() } else { None };
    *i += 1;
    v
}

/// Reads one operand at `*i` (instruction ends at `end`).
fn operand(t: &[u32], i: &mut usize, end: usize) -> Option<Operand> {
    let tok = rd(t, i, end)?;
    let comps = match tok & 3 {
        0 => 0,
        1 => 1,
        2 => 4,
        _ => return None,
    };
    let mut modified = false;
    if tok & 0x8000_0000 != 0 {
        loop {
            let e = rd(t, i, end)?;
            // Extended operand type 1 (modifier): bits 6..14 the modifier (0 none), 14..17 the minimum
            // precision, 17 non-uniform. Anything set counts as modified (only the GS pass cares).
            if e & 0x3f != 1 || (e >> 6) & 0xff != 0 || (e >> 14) & 0x7 != 0 || (e >> 17) & 1 != 0 {
                modified = true;
            }
            if e & 0x8000_0000 == 0 {
                break;
            }
        }
    }
    let ty = (tok >> 12) & 0xff;
    let dims = (tok >> 20) & 3;
    let mut idx = Vec::with_capacity(dims as usize);
    for d in 0..dims {
        let ix = match (tok >> (22 + 3 * d)) & 7 {
            0 => Index { imm: rd(t, i, end)?, rel: None },
            2 => Index { imm: 0, rel: Some(Box::new(operand(t, i, end)?)) },
            3 => {
                let imm = rd(t, i, end)?;
                Index { imm, rel: Some(Box::new(operand(t, i, end)?)) }
            }
            // 64-bit immediate indices: never seen; give up.
            _ => return None,
        };
        idx.push(ix);
    }
    let imm_words = match ty {
        ty::IMM32 => comps,
        ty::IMM64 => comps * 2,
        _ => 0,
    };
    for _ in 0..imm_words {
        rd(t, i, end)?;
    }
    Some(Operand { ty, comps, mode: (tok >> 2) & 3, sel: (tok >> 4) & 0xff, idx, modified })
}

/// One instruction: start, length in dwords, opcode.
#[derive(Clone, Copy)]
struct Ins {
    at: usize,
    len: usize,
    op: u32,
}

impl Ins {
    /// The first token after the opcode and its extended opcode tokens.
    fn body(&self, t: &[u32]) -> usize {
        let mut i = self.at;
        while t[i] & 0x8000_0000 != 0 && i + 1 < self.at + self.len {
            i += 1;
        }
        i + 1
    }
    fn operands(&self, t: &[u32]) -> Option<Vec<Operand>> {
        let end = self.at + self.len;
        let mut i = self.body(t);
        let mut v = Vec::new();
        while i < end {
            v.push(operand(t, &mut i, end)?);
        }
        (i == end).then_some(v)
    }
}

/// The program tokens of a SM 4/5 container's `SHEX`/`SHDR` part and the part's tag.
fn program(container: &[u8]) -> Option<(Vec<u32>, [u8; 4])> {
    use crate::dxilconv::find_part;
    if find_part(container, b"DXIL").is_some() {
        return None;
    }
    let (tag, part) = match find_part(container, b"SHEX") {
        Some(p) => (*b"SHEX", p),
        None => (*b"SHDR", find_part(container, b"SHDR")?),
    };
    let t: Vec<u32> = part.chunks_exact(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect();
    let total = *t.get(1)? as usize;
    (total >= 2 && total <= t.len()).then_some((t, tag))
}

fn instructions(t: &[u32]) -> Option<Vec<Ins>> {
    let total = t[1] as usize;
    let mut v = Vec::new();
    let mut i = 2;
    while i < total {
        let tok = t[i];
        let op = tok & 0x7ff;
        let len = if op == op::CUSTOMDATA { *t.get(i + 1)? as usize } else { ((tok >> 24) & 0x7f) as usize };
        if len == 0 || i + len > total {
            return None;
        }
        v.push(Ins { at: i, len, op });
        i += len;
    }
    Some(v)
}

/// The program type in the version token: 1 vertex, 2 geometry.
fn program_type(t: &[u32]) -> u32 {
    t[0] >> 16
}

/// A copy found in the GS: output lane <- (vertex, input register, lane).
type Source = (u32, u32, u32);

/// Checks the GS body; returns, for the three emitted vertices, the source of every output lane written
/// before each emit (output register * 4 + lane).
fn gs_copies(t: &[u32]) -> Result<[std::collections::BTreeMap<u32, Source>; 3], &'static str> {
    if program_type(t) != 2 {
        return Err("not a geometry shader");
    }
    let ins = instructions(t).ok_or("unreadable GS")?;
    let mut groups: [std::collections::BTreeMap<u32, Source>; 3] = Default::default();
    let mut cur = std::collections::BTreeMap::new();
    let (mut emits, mut cut, mut prim, mut topo, mut maxout) = (0usize, false, 0, 0, 0);
    let stream0 = |ins: &Ins| -> bool {
        matches!(ins.operands(t).as_deref(), Some([o]) if o.ty == ty::STREAM && o.reg() == Some(0))
    };
    for i in &ins {
        let tok = t[i.at];
        match i.op {
            op::DCL_GLOBAL_FLAGS | op::DCL_INPUT | op::DCL_INPUT_SIV | op::DCL_OUTPUT | op::DCL_OUTPUT_SIV | op::DCL_TEMPS | op::NOP => {}
            op::DCL_STREAM if stream0(i) => {}
            op::DCL_GS_INPUT_PRIMITIVE => prim = (tok >> 11) & 0x3f,
            op::DCL_GS_OUTPUT_PRIMITIVE_TOPOLOGY => topo = (tok >> 11) & 0x7f,
            op::DCL_MAX_OUTPUT_VERTEX_COUNT => maxout = *t.get(i.at + 1).ok_or("unreadable GS")?,
            op::MOV => {
                if emits >= 3 {
                    return Err("writes after the third emit");
                }
                if tok & (1 << 13) != 0 || tok & 0x8000_0000 != 0 {
                    return Err("saturated or extended mov");
                }
                let o = i.operands(t).ok_or("unreadable GS mov")?;
                let [d, s] = o.as_slice() else { return Err("unreadable GS mov") };
                if d.ty != ty::OUTPUT || d.comps != 4 || d.mode != 0 || d.modified || s.modified || s.ty != ty::INPUT {
                    return Err("not an input-to-output copy");
                }
                let reg = d.reg().ok_or("indexed output")?;
                let (vertex, ireg) = match s.idx.as_slice() {
                    [Index { imm: v, rel: None }, Index { imm: r, rel: None }] => (*v, *r),
                    _ => return Err("indexed input"),
                };
                if vertex > 2 || ireg != reg {
                    return Err("copies across registers");
                }
                for c in 0..4 {
                    if d.lanes() & 1 << c != 0 {
                        let lane = s.swizzle(c).ok_or("not a swizzled source")?;
                        if lane != c {
                            return Err("swizzles lanes");
                        }
                        cur.insert(reg * 4 + c, (vertex, ireg, lane));
                    }
                }
            }
            op::EMIT | op::EMITTHENCUT | op::EMIT_STREAM | op::EMITTHENCUT_STREAM => {
                if matches!(i.op, op::EMIT_STREAM | op::EMITTHENCUT_STREAM) && !stream0(i) {
                    return Err("emits to another stream");
                }
                if emits >= 3 || cut {
                    return Err("more than one triangle");
                }
                groups[emits] = std::mem::take(&mut cur);
                emits += 1;
                cut = matches!(i.op, op::EMITTHENCUT | op::EMITTHENCUT_STREAM);
                if cut && emits != 3 {
                    return Err("cuts mid-triangle");
                }
            }
            op::CUT | op::CUT_STREAM => {
                if (i.op == op::CUT_STREAM && !stream0(i)) || emits != 3 {
                    return Err("cuts mid-triangle");
                }
                cut = true;
            }
            op::RET if i.at + i.len == t[1] as usize => {}
            _ => return Err("other GS instructions or declarations"),
        }
    }
    // D3D10_SB_PRIMITIVE_TRIANGLE = 3, D3D10_SB_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP = 5.
    if prim != 3 || topo != 5 || maxout < 3 || emits != 3 || !cur.is_empty() {
        return Err("not one triangle in, one triangle out");
    }
    Ok(groups)
}

/// The VS output lanes per register: (written, written only with instance-uniform values). None when the VS
/// can't be followed (flow control, unreadable or indexed operands).
fn vs_uniform_outputs(t: &[u32]) -> Option<(Vec<u8>, Vec<u8>)> {
    if program_type(t) != 1 {
        return None;
    }
    let ins = instructions(t)?;
    let mut instance = vec![0u8; 64];
    let mut temps = vec![0u8; 4096];
    let (mut written, mut tainted) = (vec![0u8; 64], vec![0u8; 64]);
    fn uniform(o: &Operand, temps: &[u8], instance: &[u8]) -> bool {
        let rel_ok = o.idx.iter().all(|ix| ix.rel.as_deref().is_none_or(|r| uniform(r, temps, instance)));
        let lanes = o.lanes();
        match o.ty {
            ty::IMM32 | ty::IMM64 => true,
            ty::CONSTANT_BUFFER | ty::IMMEDIATE_CONSTANT_BUFFER => rel_ok,
            ty::TEMP => o.reg().and_then(|r| temps.get(r as usize)).is_some_and(|u| lanes & !u == 0),
            ty::INPUT => o.reg().and_then(|r| instance.get(r as usize)).is_some_and(|u| lanes & !u == 0),
            _ => false,
        }
    }
    for i in &ins {
        if op::is_decl(i.op) {
            if i.op == op::DCL_INPUT_SGV && t.get(i.at + i.len - 1) == Some(&NAME_INSTANCE_ID) {
                let mut at = i.body(t);
                let o = operand(t, &mut at, i.at + i.len - 1)?;
                *instance.get_mut(o.reg()? as usize)? |= o.lanes();
            }
            continue;
        }
        if i.op == op::RET {
            break;
        }
        if matches!(i.op, op::CUSTOMDATA | op::NOP) {
            continue;
        }
        if op::is_flow(i.op) {
            return None;
        }
        let ops = i.operands(t)?;
        let (dests, uni): (&[Operand], bool) = if op::is_alu(i.op) && !ops.is_empty() {
            (&ops[..1], ops[1..].iter().all(|s| uniform(s, &temps, &instance)))
        } else {
            // Anything else: every temp or output it names may be written with anything.
            (&ops[..], false)
        };
        for d in dests {
            let lanes = d.lanes();
            match d.ty {
                ty::TEMP => {
                    let u = temps.get_mut(d.reg()? as usize)?;
                    *u = if uni { *u | lanes } else { *u & !lanes };
                }
                ty::OUTPUT => {
                    let r = d.reg()? as usize;
                    *written.get_mut(r)? |= lanes;
                    if !uni {
                        tainted[r] |= lanes;
                    }
                }
                _ if d.ty == ty::NULL || !op::is_alu(i.op) => {}
                // An ALU result into an indexable temp or anything unexpected: give up.
                _ => return None,
            }
        }
    }
    Some((written, tainted))
}

fn same(a: &Element, b: &Element) -> bool {
    a.name.eq_ignore_ascii_case(&b.name) && a.index == b.index && a.sysval == b.sysval && a.component_type == b.component_type && a.register == b.register && a.mask == b.mask
}

/// The tag of the output signature part (`OSGN`, `OSG5`, `OSG1`).
fn output_sig_tag(container: &[u8]) -> Option<&'static [u8; 4]> {
    [b"OSGN", b"OSG5", b"OSG1"].into_iter().find(|t| crate::dxilconv::find_part(container, t).is_some())
}

/// Whether a SM 4/5 pixel shader has a constant-interpolated (flat) input other than a system value. Without
/// the GS such an input comes from the rasterizer's provoking vertex instead of the GS's first output vertex,
/// which may differ (odd triangles of a strip reach the GS reordered).
fn ps_reads_flat(ps: &[u8]) -> Option<bool> {
    let (t, _) = program(ps)?;
    let ins = instructions(&t)?;
    // dcl_input_ps: bits 11..15 of the opcode token are the interpolation mode, 1 = constant.
    Some(ins.iter().any(|i| i.op == op::DCL_INPUT_PS && (t[i.at] >> 11) & 0xf == 1))
}

/// The VS rewritten to draw without `gs`, or why the pipeline doesn't match. `ps` may be empty.
pub fn rewrite(vs: &[u8], gs: &[u8], ps: &[u8]) -> Result<Vec<u8>, &'static str> {
    let (vt, vtag) = program(vs).ok_or("VS is not SM 4/5 bytecode")?;
    let (gt, _) = program(gs).ok_or("GS is not SM 4/5 bytecode")?;
    let groups = gs_copies(&gt)?;
    if !ps.is_empty() && ps_reads_flat(ps).unwrap_or(true) {
        return Err("PS reads flat inputs (or isn't SM 4/5 bytecode)");
    }
    if output_sig_tag(vs) != Some(b"OSGN") || crate::dxilconv::find_part(gs, b"ISGN").is_none() {
        return Err("signature parts");
    }
    let vs_out = crate::sig::parse(vs, Kind::Output).ok_or("no VS output signature")?;
    let gs_in = crate::sig::parse(gs, Kind::Input).ok_or("no GS input signature")?;
    let gs_out = crate::sig::parse(gs, Kind::Output).ok_or("no GS output signature")?;
    if vs_out.len() != gs_in.len() || !vs_out.iter().zip(&gs_in).all(|(a, b)| same(a, b)) {
        return Err("VS outputs differ from GS inputs");
    }
    if gs_out.len() != vs_out.len() || gs_out.iter().any(|e| e.stream != 0) {
        return Err("GS outputs differ from its inputs");
    }
    // Each VS element gets the GS output element at the same register and mask.
    let mut new_out = Vec::with_capacity(vs_out.len());
    let mut rtai = None;
    for v in &vs_out {
        let mut m = gs_out.iter().filter(|g| g.register == v.register && g.mask == v.mask);
        let (Some(g), None) = (m.next(), m.next()) else { return Err("GS outputs differ from its inputs") };
        if g.component_type != v.component_type {
            return Err("GS output types differ");
        }
        if g.sysval != v.sysval {
            if g.sysval != NAME_RTAI || v.sysval != 0 || rtai.is_some() {
                return Err("GS output system values differ");
            }
            rtai = Some(g.clone());
        }
        new_out.push(g.clone());
    }
    let rtai = rtai.ok_or("no SV_RenderTargetArrayIndex")?;
    // Registers holding more than one element: the declaration can't be split here.
    if vs_out.iter().filter(|e| e.register == rtai.register).count() != 1 {
        return Err("index register shared");
    }
    // Every output lane is written before each emit, from that vertex (the index from any vertex).
    for (k, g) in groups.iter().enumerate() {
        let lanes: usize = gs_out.iter().map(|e| e.mask.count_ones() as usize).sum();
        if g.len() != lanes {
            return Err("GS doesn't write every output for every vertex");
        }
        for e in &gs_out {
            for c in 0..4 {
                if e.mask & 1 << c == 0 {
                    continue;
                }
                let Some(&(vertex, _, _)) = g.get(&(e.register * 4 + c)) else {
                    return Err("GS doesn't write every output for every vertex");
                };
                if e.sysval != NAME_RTAI && vertex != k as u32 {
                    return Err("GS reorders vertices");
                }
            }
        }
    }
    // The index lanes must hold one value per draw instance.
    let (written, tainted) = vs_uniform_outputs(&vt).ok_or("VS not analysable")?;
    let r = rtai.register as usize;
    let m = rtai.mask;
    if written.get(r).is_none_or(|w| w & m != m) || tainted[r] & m != 0 {
        return Err("VS index not instance-uniform");
    }
    // The VS's declaration of the index register becomes dcl_output_siv ..., rendertarget_array_index.
    let ins = instructions(&vt).ok_or("unreadable VS")?;
    let mut decl = None;
    for i in &ins {
        if matches!(i.op, op::DCL_OUTPUT | op::DCL_OUTPUT_SGV | op::DCL_OUTPUT_SIV) {
            let mut at = i.body(&vt);
            let end = if i.op == op::DCL_OUTPUT { i.at + i.len } else { i.at + i.len - 1 };
            let o = operand(&vt, &mut at, end).ok_or("unreadable VS")?;
            if o.ty == ty::OUTPUT && o.reg() == Some(rtai.register) {
                if decl.is_some() || i.op != op::DCL_OUTPUT || o.lanes() != m || i.len != 3 || vt[i.at] & 0x8000_0000 != 0 {
                    return Err("VS index declaration");
                }
                decl = Some(*i);
            }
        }
    }
    let decl = decl.ok_or("VS index declaration")?;
    let mut nt = Vec::with_capacity(vt.len() + 1);
    nt.extend_from_slice(&vt[..decl.at]);
    nt.push((vt[decl.at] & !(0x7ff | 0x7f << 24)) | op::DCL_OUTPUT_SIV | 4 << 24);
    nt.extend_from_slice(&vt[decl.at + 1..decl.at + 3]);
    nt.push(NAME_RTAI);
    nt.extend_from_slice(&vt[decl.at + 3..]);
    nt[1] += 1;
    let shex: Vec<u8> = nt.iter().flat_map(|w| w.to_le_bytes()).collect();
    let osgn = osgn(vs, &new_out).ok_or("VS output signature")?;
    replace_parts(vs, &[(b"OSGN", &osgn), (&vtag, &shex)]).ok_or("VS container")
}

/// An OSGN part with `elems` (24-byte elements), the read/write byte of each taken from the original part.
fn osgn(container: &[u8], elems: &[Element]) -> Option<Vec<u8>> {
    let old = crate::dxilconv::find_part(container, b"OSGN")?;
    let first = u32::from_le_bytes(old.get(4..8)?.try_into().ok()?) as usize;
    let mut v = Vec::new();
    v.extend((elems.len() as u32).to_le_bytes());
    v.extend(8u32.to_le_bytes());
    let mut strings = Vec::new();
    let base = 8 + 24 * elems.len();
    for (n, e) in elems.iter().enumerate() {
        let name_at = base + strings.len();
        strings.extend(e.name.as_bytes());
        strings.push(0);
        let rw = *old.get(first + 24 * n + 21)?;
        v.extend((name_at as u32).to_le_bytes());
        v.extend(e.index.to_le_bytes());
        v.extend(e.sysval.to_le_bytes());
        v.extend(e.component_type.to_le_bytes());
        v.extend(e.register.to_le_bytes());
        v.extend([e.mask, rw, 0, 0]);
    }
    while strings.len() % 4 != 0 {
        strings.push(0xab);
    }
    v.extend(strings);
    Some(v)
}

/// The container with the named parts' data replaced (the checksum zeroed: nothing downstream checks it).
fn replace_parts(container: &[u8], new: &[(&[u8; 4], &[u8])]) -> Option<Vec<u8>> {
    let rd = |o: usize| -> Option<u32> { container.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())) };
    let count = rd(28)? as usize;
    let mut parts = Vec::with_capacity(count);
    for i in 0..count {
        let off = rd(32 + 4 * i)? as usize;
        let tag: [u8; 4] = container.get(off..off + 4)?.try_into().ok()?;
        let size = rd(off + 4)? as usize;
        let data = new.iter().find(|(t, _)| **t == tag).map_or(container.get(off + 8..off + 8 + size)?, |(_, d)| *d);
        parts.push((tag, data));
    }
    let mut v = Vec::new();
    v.extend(b"DXBC");
    v.extend([0u8; 16]);
    v.extend(rd(20)?.to_le_bytes());
    v.extend(0u32.to_le_bytes()); // total size, below
    v.extend((count as u32).to_le_bytes());
    let mut off = 32 + 4 * count;
    for (_, d) in &parts {
        v.extend((off as u32).to_le_bytes());
        off += 8 + d.len();
    }
    for (tag, d) in &parts {
        v.extend(tag);
        v.extend((d.len() as u32).to_le_bytes());
        v.extend(*d);
    }
    let total = v.len() as u32;
    v[24..28].copy_from_slice(&total.to_le_bytes());
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sig_part(elems: &[(&str, u32, u32, u32, u32, u8, u8)], stream: bool) -> Vec<u8> {
        let size = if stream { 28 } else { 24 };
        let mut v = Vec::new();
        v.extend((elems.len() as u32).to_le_bytes());
        v.extend(8u32.to_le_bytes());
        let base = 8 + size * elems.len();
        let mut strings = Vec::new();
        for (name, index, sv, ct, reg, mask, rw) in elems {
            if stream {
                v.extend(0u32.to_le_bytes());
            }
            v.extend(((base + strings.len()) as u32).to_le_bytes());
            strings.extend(name.as_bytes());
            strings.push(0);
            for x in [*index, *sv, *ct, *reg] {
                v.extend(x.to_le_bytes());
            }
            v.extend([*mask, *rw, 0, 0]);
        }
        v.extend(strings);
        while v.len() % 4 != 0 {
            v.push(0);
        }
        v
    }

    fn container(parts: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut v = b"DXBC".to_vec();
        v.extend([0u8; 16]);
        v.extend(1u32.to_le_bytes());
        v.extend(0u32.to_le_bytes());
        v.extend((parts.len() as u32).to_le_bytes());
        let mut off = 32 + 4 * parts.len();
        for (_, d) in parts {
            v.extend((off as u32).to_le_bytes());
            off += 8 + d.len();
        }
        for (t, d) in parts {
            v.extend(*t);
            v.extend((d.len() as u32).to_le_bytes());
            v.extend(d);
        }
        let n = v.len() as u32;
        v[24..28].copy_from_slice(&n.to_le_bytes());
        v
    }

    fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    // The shape of UE4's translucency-volume pair (WriteToSliceMainVS / WriteToSliceMainGS, as in Hellblade):
    //   vs_5_0: dcl_constantbuffer cb0[2]; dcl_input v0.xy, v1.xy; dcl_input_sgv v2.x, instance_id;
    //           dcl_output o0.xy; dcl_output_siv o1.xyzw, position; dcl_output o2.x;
    //           mov o0.xy, v1.xyxx; mov o1.xy, v0.xyxx; mov o1.zw, l(0,0,0,1); iadd o2.x, v2.x, cb0[0].x; ret
    //   gs_5_0: triangle in, trianglestrip out, maxvertexcount 3; for k in 0..3: mov o0.xy, v[k][0].xyxx;
    //           mov o1, v[k][1]; mov o2.x, v[k][2].x; emit_stream m0. ret
    const VS_SHEX: [u32; 54] = [
        0x00010050, 54, 0x0100086a, 0x04000059, 0x00208e46, 0, 2, 0x0300005f, 0x00101032, 0, 0x0300005f, 0x00101032, 1, 0x04000060, 0x00101012, 2, 8,
        0x03000065, 0x00102032, 0, 0x04000067, 0x001020f2, 1, 1, 0x03000065, 0x00102012, 2, 0x05000036, 0x00102032, 0, 0x00101046, 1,
        0x05000036, 0x00102032, 1, 0x00101046, 0, 0x08000036, 0x001020c2, 1, 0x00004002, 0, 0, 0, 0x3f800000, 0x0800001e, 0x00102012, 2,
        0x0010100a, 2, 0x0020800a, 0, 0, 0x0100003e,
    ];
    const GS_SHEX: [u32; 98] = [
        0x00020050, 98, 0x0100086a, 0x0400005f, 0x00201032, 3, 0, 0x05000061, 0x002010f2, 3, 1, 1, 0x0400005f, 0x00201012, 3, 2, 0x0100185d,
        0x0300008f, 0x00110000, 0, 0x0100285c, 0x03000065, 0x00102032, 0, 0x04000067, 0x001020f2, 1, 1, 0x04000067, 0x00102012, 2, 4,
        0x0200005e, 3, 0x06000036, 0x00102032, 0, 0x00201046, 0, 0, 0x06000036, 0x001020f2, 1, 0x00201e46, 0, 1, 0x06000036, 0x00102012, 2,
        0x0020100a, 0, 2, 0x03000075, 0x00110000, 0, 0x06000036, 0x00102032, 0, 0x00201046, 1, 0, 0x06000036, 0x001020f2, 1, 0x00201e46, 1,
        1, 0x06000036, 0x00102012, 2, 0x0020100a, 1, 2, 0x03000075, 0x00110000, 0, 0x06000036, 0x00102032, 0, 0x00201046, 2, 0, 0x06000036,
        0x001020f2, 1, 0x00201e46, 2, 1, 0x06000036, 0x00102012, 2, 0x0020100a, 2, 2, 0x03000075, 0x00110000, 0, 0x0100003e,
    ];

    fn pair(vs_shex: &[u32], gs_shex: &[u32]) -> (Vec<u8>, Vec<u8>) {
        let vs_in = sig_part(&[("ATTRIBUTE", 0, 0, 3, 0, 3, 3), ("ATTRIBUTE", 1, 0, 3, 1, 3, 3), ("SV_InstanceID", 0, 8, 1, 2, 1, 1)], false);
        let vs_out = sig_part(&[("TEXCOORD", 0, 0, 3, 0, 3, 12), ("SV_POSITION", 0, 1, 3, 1, 15, 0), ("TEXCOORD", 1, 0, 1, 2, 1, 14)], false);
        let gs_in = sig_part(&[("TEXCOORD", 0, 0, 3, 0, 3, 3), ("SV_POSITION", 0, 1, 3, 1, 15, 15), ("TEXCOORD", 1, 0, 1, 2, 1, 1)], false);
        let gs_out = sig_part(&[("TEXCOORD", 0, 0, 3, 0, 3, 12), ("SV_POSITION", 0, 1, 3, 1, 15, 0), ("SV_RenderTargetArrayIndex", 0, 4, 1, 2, 1, 14)], true);
        let vs = container(&[(b"ISGN", vs_in), (b"OSGN", vs_out), (b"SHEX", words(vs_shex))]);
        let gs = container(&[(b"ISGN", gs_in), (b"OSG5", gs_out), (b"SHEX", words(gs_shex))]);
        (vs, gs)
    }

    #[test]
    fn write_to_slice() {
        let (vs, gs) = pair(&VS_SHEX, &GS_SHEX);
        let out = rewrite(&vs, &gs, &[]).unwrap();
        let sig = crate::sig::parse(&out, Kind::Output).unwrap();
        assert_eq!(sig[2].name, "SV_RenderTargetArrayIndex");
        assert_eq!((sig[2].sysval, sig[2].register, sig[2].mask), (NAME_RTAI, 2, 1));
        assert_eq!(sig[0].name, "TEXCOORD");
        let (t, _) = program(&out).unwrap();
        assert_eq!(t[1], 55);
        assert_eq!(&t[24..28], &[0x04000067, 0x00102012, 2, NAME_RTAI]);
        assert_eq!(&t[28..], &VS_SHEX[27..]);
        // The input signature is untouched.
        assert_eq!(crate::sig::parse(&out, Kind::Input).unwrap().len(), 3);
    }

    fn ps(interpolation: u32) -> Vec<u8> {
        // ps_5_0: dcl_input_ps <interpolation> v0.xy; dcl_output o0.xyzw; mov o0, l(0, 0, 0, 0); ret
        let t = [
            0x00000050, 17, 0x03000062 | interpolation << 11, 0x00101032, 0, 0x03000065, 0x001020f2, 0, 0x08000036, 0x001020f2, 0, 0x00004002, 0, 0, 0, 0,
            0x0100003e,
        ];
        container(&[(b"SHEX", words(&t))])
    }

    #[test]
    fn flat_ps_input_keeps_emulation() {
        let (vs, gs) = pair(&VS_SHEX, &GS_SHEX);
        // Linear (2): fine. Constant (1): kept.
        assert!(rewrite(&vs, &gs, &ps(2)).is_ok());
        assert_eq!(rewrite(&vs, &gs, &ps(1)), Err("PS reads flat inputs (or isn't SM 4/5 bytecode)"));
    }

    #[test]
    fn index_from_vertex_id_keeps_emulation() {
        // iadd o2.x, v2.x, cb0[0].x with v2 declared as SV_VertexID (6) instead of SV_InstanceID.
        let mut vs = VS_SHEX;
        vs[16] = 6;
        let (vs, gs) = pair(&vs, &GS_SHEX);
        assert_eq!(rewrite(&vs, &gs, &[]), Err("VS index not instance-uniform"));
    }

    #[test]
    fn index_from_attribute_keeps_emulation() {
        // iadd o2.x, v0.x (a vertex attribute), cb0[0].x.
        let mut vs = VS_SHEX;
        vs[49] = 0;
        let (vs, gs) = pair(&vs, &GS_SHEX);
        assert_eq!(rewrite(&vs, &gs, &[]), Err("VS index not instance-uniform"));
    }

    #[test]
    fn reordered_vertices_keep_emulation() {
        // The first emitted vertex's TEXCOORD0 from input vertex 1.
        let mut gs = GS_SHEX;
        gs[38] = 1;
        let (vs, gs) = pair(&VS_SHEX, &gs);
        assert_eq!(rewrite(&vs, &gs, &[]), Err("GS reorders vertices"));
    }

    #[test]
    fn missing_write_keeps_emulation() {
        // The second vertex's position copy becomes a nop (len 1) + padding nops.
        let mut gs = GS_SHEX;
        for w in &mut gs[61..67] {
            *w = 0x0100003a;
        }
        let (vs, gs) = pair(&VS_SHEX, &gs);
        assert_eq!(rewrite(&vs, &gs, &[]), Err("GS doesn't write every output for every vertex"));
    }

    #[test]
    fn swizzled_copy_keeps_emulation() {
        // mov o0.xy, v[0][0].yxxx
        let mut gs = GS_SHEX;
        gs[37] = 0x00201016;
        let (vs, gs) = pair(&VS_SHEX, &gs);
        assert_eq!(rewrite(&vs, &gs, &[]), Err("swizzles lanes"));
    }

    #[test]
    fn extra_instruction_keeps_emulation() {
        // The trailing ret becomes an add.
        let mut gs = GS_SHEX.to_vec();
        gs.pop();
        gs.extend([0x09000000, 0x00102012, 2, 0x0020100a, 0, 2, 0x0020100a]);
        gs.extend([0, 2, 0x0100003e]);
        gs[1] = gs.len() as u32;
        let (vs, gs) = pair(&VS_SHEX, &gs);
        assert!(rewrite(&vs, &gs, &[]).is_err());
    }
}
