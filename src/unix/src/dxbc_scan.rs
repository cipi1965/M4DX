// SPDX-License-Identifier: LGPL-3.0-or-later
//! UAV use of shader model 4/5 bytecode (DXBC with a `SHDR`/`SHEX` part, no `DXIL` and no `PSV0`), from its
//! token stream: M4DX_DXBC_SCAN=1 (opt-in).
//!
//! Without it, sig::accesses_uavs and sig::writes_uavs can't read such shaders and count every one as
//! accessing and writing UAVs (Hellblade, an SM5 game: every draw `Du ... 1 1 1`), which makes the sync
//! treat every vertex shader as a UAV writer: UAV barriers wait for vertex work, render passes aren't
//! carried into the next list, transitions out of UNORDERED_ACCESS end the pass. SM 4/5 shaders must
//! declare every UAV they use (`dcl_uav_typed`, `dcl_uav_raw`, `dcl_uav_structured`; there is no
//! descriptor-heap indexing), and write them only through store and atomic instructions.
//!
//! `bindings` (M4DX_DXBC_BINDINGS) reads the resource declarations themselves: SM 4/5.0 declares every
//! constant buffer, sampler, SRV and UAV it uses with one register each (`scan_decls`), which stands in for the
//! RDEF reflection part Unreal Engine 4 strips from its cooked shaders.
//!
//! The opcode numbers are those of the public D3D11 tokenized program format (d3d11tokenizedprogramformat.hpp,
//! Windows SDK): written here from the format's documentation; no code was copied.

/// dcl_unordered_access_view_typed / _raw / _structured.
const DCL_UAV: std::ops::RangeInclusive<u32> = 156..=158;
/// store_uav_typed, store_raw, store_structured (raw/structured stores may also target thread-group shared
/// memory: counted as writes, which only over-approximates).
const STORES: [u32; 3] = [164, 166, 168];
/// atomic_and .. atomic_umin (169..=177), imm_atomic_alloc / _consume (178, 179), imm_atomic_iadd ..
/// imm_atomic_umin (180..=189).
const ATOMICS: std::ops::RangeInclusive<u32> = 169..=189;
/// customdata: its length is in the next dword.
const CUSTOMDATA: u32 = 53;

/// (declares a UAV, may write one) for SM 4/5 bytecode; None when the container isn't such bytecode or its
/// token stream can't be walked (then the callers' "unknown counts as yes" applies).
pub fn uav_use(container: &[u8]) -> Option<(bool, bool)> {
    use crate::dxilconv::find_part;
    if find_part(container, b"DXIL").is_some() || find_part(container, b"PSV0").is_some() {
        return None;
    }
    let code = find_part(container, b"SHEX").or_else(|| find_part(container, b"SHDR"))?;
    let rd = |i: usize| -> Option<u32> { code.get(i * 4..i * 4 + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())) };
    // Version token, then the length of the whole program in dwords.
    let total = (rd(1)? as usize).min(code.len() / 4);
    let mut i = 2;
    let (mut declares, mut writes) = (false, false);
    while i < total {
        let tok = rd(i)?;
        let op = tok & 0x7ff;
        let len = if op == CUSTOMDATA { rd(i + 1)? as usize } else { ((tok >> 24) & 0x7f) as usize };
        if len == 0 {
            return None;
        }
        if DCL_UAV.contains(&op) {
            declares = true;
        } else if STORES.contains(&op) || ATOMICS.contains(&op) {
            writes = true;
        }
        i += len;
    }
    if i != total {
        return None;
    }
    // Writes without a declared UAV go to shared memory (compute shaders).
    Some((declares, declares && writes))
}

/// div, resinfo, rsq, sample_info, rcp: dxilconv makes a division or a reciprocal square root of them.
const DIVIDES: [u32; 5] = [14, 61, 68, 111, 129];

/// Whether SM 4/5 bytecode has an instruction that rw::FAST_DIV shortens; also yes when the token stream can't be walked.
pub fn divides(container: &[u8]) -> bool {
    use crate::dxilconv::find_part;
    let Some(code) = find_part(container, b"SHEX").or_else(|| find_part(container, b"SHDR")) else { return true };
    let rd = |i: usize| -> Option<u32> { code.get(i * 4..i * 4 + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())) };
    let total = rd(1).map_or(0, |n| (n as usize).min(code.len() / 4));
    let mut i = 2;
    while i < total {
        let Some(tok) = rd(i) else { return true };
        let op = tok & 0x7ff;
        let len = if op == CUSTOMDATA { rd(i + 1).unwrap_or(0) as usize } else { ((tok >> 24) & 0x7f) as usize };
        if len == 0 || DIVIDES.contains(&op) {
            return true;
        }
        i += len;
    }
    i != total
}

/// dcl_resource, dcl_constant_buffer, dcl_sampler; dcl_resource_raw and dcl_resource_structured.
const DCL_SRV: [u32; 3] = [88, 161, 162];
const DCL_CB: u32 = 89;
const DCL_SAMPLER: u32 = 90;
/// interface_call, dcl_function_body, dcl_function_table, dcl_interface: SM 5.0 class linkage, where a resource
/// operand may be indexed through an interface's `this` data. Never seen in games' shaders; not read.
const CLASS_LINKAGE: [u32; 4] = [120, 144, 145, 146];
/// Operand types: D3D10_SB_OPERAND_TYPE_SAMPLER, _RESOURCE, _CONSTANT_BUFFER, D3D11_SB_OPERAND_TYPE_UNORDERED_ACCESS_VIEW.
const OPERAND_SAMPLER: u32 = 6;
const OPERAND_RESOURCE: u32 = 7;
const OPERAND_CB: u32 = 8;
const OPERAND_UAV: u32 = 30;

/// Every register SM 4.0-5.0 bytecode declares (constant buffers, samplers, SRVs, UAVs), in declaration order:
/// the walk behind `bindings`. SM 4/5.0 must declare each resource it uses, one register per declaration (no
/// resource arrays, ranges or spaces, no descriptor-heap indexing), so the declarations are the shader's whole
/// binding set. None for anything this can't vouch for: other containers (DXIL, PSV0), SM 5.1, class linkage,
/// a declaration it can't read (an operand type that doesn't match the opcode, not a 1-D immediate register,
/// 2-D for a constant buffer's register and size, an index outside the instruction), or a token stream it
/// can't walk to its declared end.
fn scan_decls(container: &[u8]) -> Option<Vec<(crate::sig::Class, u32)>> {
    use crate::dxilconv::find_part;
    use crate::sig::Class;
    if find_part(container, b"DXIL").is_some() || find_part(container, b"PSV0").is_some() {
        return None;
    }
    let code = find_part(container, b"SHEX").or_else(|| find_part(container, b"SHDR"))?;
    let rd = |i: usize| -> Option<u32> { code.get(i * 4..i * 4 + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())) };
    // Version token: minor bits 0-3, major bits 4-7.
    let ver = rd(0)?;
    let (major, minor) = ((ver >> 4) & 0xf, ver & 0xf);
    if major > 5 || (major == 5 && minor >= 1) {
        return None;
    }
    let total = (rd(1)? as usize).min(code.len() / 4);
    let mut regs = Vec::new();
    let mut i = 2;
    while i < total {
        let tok = rd(i)?;
        let op = tok & 0x7ff;
        let len = if op == CUSTOMDATA { rd(i + 1)? as usize } else { ((tok >> 24) & 0x7f) as usize };
        if len == 0 || CLASS_LINKAGE.contains(&op) {
            return None;
        }
        let class = match op {
            DCL_CB => Some((Class::Cbv, OPERAND_CB)),
            DCL_SAMPLER => Some((Class::Sampler, OPERAND_SAMPLER)),
            _ if DCL_SRV.contains(&op) => Some((Class::Srv, OPERAND_RESOURCE)),
            _ if DCL_UAV.contains(&op) => Some((Class::Uav, OPERAND_UAV)),
            _ => None,
        };
        if let Some((class, want)) = class {
            // Extended opcode tokens, the operand token and its extended tokens, then the register index
            // (constant buffers: 2-D, register and size), all inside the instruction.
            let mut o = i + 1;
            if tok & 0x8000_0000 != 0 {
                while rd(o)? & 0x8000_0000 != 0 {
                    o += 1;
                }
                o += 1;
            }
            let t = rd(o)?;
            let mut k = o;
            while rd(k)? & 0x8000_0000 != 0 {
                k += 1;
            }
            let dims = (t >> 20) & 3;
            let immediate = (0..dims).all(|d| (t >> (22 + 3 * d)) & 7 == 0);
            if (t >> 12) & 0xff != want || !(dims == 1 || (op == DCL_CB && dims == 2)) || !immediate || k + dims as usize >= i + len {
                return None;
            }
            regs.push((class, rd(k + 1)?));
        }
        i += len;
    }
    (i == total).then_some(regs)
}

/// The resource bindings SM 4.0-5.0 bytecode declares (`scan_decls`: dcl_resource*, dcl_unordered_access_view*,
/// dcl_constant_buffer, dcl_sampler), one register each, space 0: the reflection-free stand-in for RDEF
/// (M4DX_DXBC_BINDINGS, sig::class_bindings_rdef_decl). None: unknown (the callers' "reads anything").
pub fn bindings(container: &[u8]) -> Option<Vec<crate::sig::Binding>> {
    Some(scan_decls(container)?.into_iter().map(|(class, reg)| crate::sig::Binding { class, space: 0, lower: reg, upper: reg }).collect())
}

/// M4DX_DXBC_SCAN: sig::accesses_uavs / writes_uavs read SM 4/5 bytecode with `uav_use`. On by default since
/// 2026-12-09 (with M4DX_PASS_KEEP=l: M2 Pro Hellblade +8.4 %); `M4DX_DXBC_SCAN=0` turns it off.
pub fn enabled() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_DXBC_SCAN").map_or(true, |v| v.trim() != "0"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A DXBC container with one part.
    fn container(fourcc: &[u8; 4], data: &[u32]) -> Vec<u8> {
        let mut v = b"DXBC".to_vec();
        v.extend([0u8; 16]); // checksum
        v.extend(1u32.to_le_bytes()); // version
        let part_off = 32 + 4;
        let size = 8 + data.len() * 4;
        v.extend(((part_off + size) as u32).to_le_bytes());
        v.extend(1u32.to_le_bytes()); // part count
        v.extend((part_off as u32).to_le_bytes());
        v.extend(fourcc);
        v.extend(((data.len() * 4) as u32).to_le_bytes());
        for d in data {
            v.extend(d.to_le_bytes());
        }
        v
    }

    fn ins(op: u32, len: u32) -> Vec<u32> {
        let mut v = vec![op | (len << 24)];
        v.resize(len as usize, 0);
        v
    }

    fn program(ops: &[Vec<u32>]) -> Vec<u32> {
        let body: Vec<u32> = ops.iter().flatten().copied().collect();
        let mut v = vec![0x0001_0050, (body.len() + 2) as u32];
        v.extend(body);
        v
    }

    #[test]
    fn divisions() {
        let has = |ops: &[Vec<u32>]| divides(&container(b"SHEX", &program(ops)));
        assert!(!has(&[ins(95, 3), ins(54, 5), ins(62, 1)]));
        assert!([14, 61, 68, 111, 129].iter().all(|op| has(&[ins(54, 5), ins(*op, 7), ins(62, 1)])));
        // A constant table (customdata, its length in the second dword) that holds a div token isn't one.
        assert!(!has(&[vec![53, 4, 14 | 7 << 24, 0], ins(62, 1)]));
        // A stream that can't be walked counts as yes.
        assert!(has(&[vec![54]]) && divides(b"DXBC"));
    }

    #[test]
    fn dxbc_uav_rules() {
        // dcl_input (95), mov (54), ret (62): no UAV.
        let vs = program(&[ins(95, 3), ins(54, 5), ins(62, 1)]);
        assert_eq!(uav_use(&container(b"SHEX", &vs)), Some((false, false)));
        // A declared UAV, read only (ld_uav_typed 163).
        let rd = program(&[ins(156, 4), ins(163, 7), ins(62, 1)]);
        assert_eq!(uav_use(&container(b"SHEX", &rd)), Some((true, false)));
        // Stores and atomics write.
        for op in [164, 166, 168, 169, 177, 178, 189] {
            let w = program(&[ins(158, 4), ins(op, 6), ins(62, 1)]);
            assert_eq!(uav_use(&container(b"SHDR", &w)), Some((true, true)), "op {op}");
        }
        // Customdata (immediate constant buffer) skipped by its own length.
        let mut icb = vec![CUSTOMDATA, 6, 1, 2, 3, 4];
        icb.extend(ins(62, 1));
        let p = program(&[icb]);
        assert_eq!(uav_use(&container(b"SHEX", &p)), Some((false, false)));
        // Shared-memory stores without a UAV.
        let g = program(&[ins(159, 4), ins(166, 6), ins(62, 1)]);
        assert_eq!(uav_use(&container(b"SHEX", &g)), Some((false, false)));
        // Broken streams and other containers: unknown.
        let mut bad = program(&[ins(54, 5)]);
        bad[2] = 54; // length 0
        assert_eq!(uav_use(&container(b"SHEX", &bad)), None);
        assert_eq!(uav_use(&container(b"DXIL", &vs)), None);
    }

    /// A DXBC container with several parts, in order.
    fn container_parts(parts: &[(&[u8; 4], &[u32])]) -> Vec<u8> {
        let mut v = b"DXBC".to_vec();
        v.extend([0u8; 16]); // checksum
        v.extend(1u32.to_le_bytes()); // version
        let header = 32 + 4 * parts.len();
        let size: usize = header + parts.iter().map(|(_, d)| 8 + d.len() * 4).sum::<usize>();
        v.extend((size as u32).to_le_bytes());
        v.extend((parts.len() as u32).to_le_bytes());
        let mut off = header;
        for (_, d) in parts {
            v.extend((off as u32).to_le_bytes());
            off += 8 + d.len() * 4;
        }
        for (fourcc, d) in parts {
            v.extend(*fourcc);
            v.extend(((d.len() * 4) as u32).to_le_bytes());
            for w in *d {
                v.extend(w.to_le_bytes());
            }
        }
        v
    }

    /// Operand tokens of declarations: 1-D immediate (t#, u#, s#) and 2-D immediate (cb#[size]).
    fn op1(ty: u32) -> u32 {
        (ty << 12) | (1 << 20)
    }
    fn op2(ty: u32) -> u32 {
        (ty << 12) | (2 << 20) | 2 | (0xe4 << 4)
    }

    /// The declarations of an FXC-style vs_5_0 with stripped reflection: cb0[4], cb2[1], s1, t0 (texture2d),
    /// t5 (raw), t6 (structured, stride 16), u2 (typed), then dcl_input, an `ld` with an extended opcode
    /// token (texel offsets) and ret.
    fn vs50() -> Vec<u32> {
        let cb0 = vec![89 | (4 << 24), op2(8), 0, 4];
        let cb2 = vec![89 | (1 << 11) | (4 << 24), op2(8), 2, 1]; // dynamicIndexed access pattern
        let s1 = vec![90 | (3 << 24), op1(6), 1];
        let t0 = vec![88 | (3 << 11) | (4 << 24), op1(7), 0, 0x5555];
        let t5 = vec![161 | (3 << 24), op1(7), 5];
        let t6 = vec![162 | (4 << 24), op1(7), 6, 16];
        let u2 = vec![156 | (3 << 11) | (4 << 24), op1(30), 2, 0x5555];
        // ld_aoffimmi(1,0,0) r0, v0, t0: opcode token with the extended bit, one extended token.
        let ld = vec![45 | (1 << 31) | (8 << 24), 0x0000_0201, 0x0010_0000 | 2, 0, 0x0010_1000 | 2, 0, op1(7) | 2, 0];
        program(&[cb0, cb2, s1, t0, t5, t6, u2, ins(95, 3), ld, ins(62, 1)])
    }

    #[test]
    fn dxbc_bindings_stripped() {
        use crate::sig::{class_bindings_rdef, class_bindings_rdef_decl, Class};
        let isgn: &[u32] = &[0, 8];
        let p = vs50();
        // UE4's cooked shaders: signatures and code, no RDEF (and no STAT).
        let c = container_parts(&[(b"ISGN", isgn), (b"OSGN", isgn), (b"SHEX", &p[..])]);
        let b = bindings(&c).unwrap();
        let got: Vec<(Class, u32, u32, u32)> = b.iter().map(|b| (b.class, b.space, b.lower, b.upper)).collect();
        assert_eq!(
            got,
            vec![
                (Class::Cbv, 0, 0, 0),
                (Class::Cbv, 0, 2, 2),
                (Class::Sampler, 0, 1, 1),
                (Class::Srv, 0, 0, 0),
                (Class::Srv, 0, 5, 5),
                (Class::Srv, 0, 6, 6),
                (Class::Uav, 0, 2, 2)
            ]
        );
        // sig: only with `decl`; per class.
        assert!(class_bindings_rdef(&c, Class::Srv).is_none());
        assert!(class_bindings_rdef_decl(&c, Class::Srv, false).is_none());
        let srv = class_bindings_rdef_decl(&c, Class::Srv, true).unwrap();
        assert_eq!(srv.iter().map(|b| b.lower).collect::<Vec<_>>(), vec![0, 5, 6]);
        let uav = class_bindings_rdef_decl(&c, Class::Uav, true).unwrap();
        assert_eq!(uav.iter().map(|b| b.lower).collect::<Vec<_>>(), vec![2]);
        // A shader that declares no SRV: known and empty (reads none), not unknown.
        let cb_only = program(&[vec![89 | (4 << 24), op2(8), 0, 4], ins(62, 1)]);
        let c2 = container_parts(&[(b"ISGN", isgn), (b"SHEX", &cb_only[..])]);
        assert!(class_bindings_rdef_decl(&c2, Class::Srv, true).is_some_and(|b| b.is_empty()));
        // With an RDEF part, RDEF wins (here: an empty one, 0 bindings).
        let rdef: &[u32] = &[0, 0, 0, 28, 0xfffe_0500, 0, 0];
        let c3 = container_parts(&[(b"RDEF", rdef), (b"ISGN", isgn), (b"SHEX", &p[..])]);
        assert!(class_bindings_rdef_decl(&c3, Class::Srv, true).is_some_and(|b| b.is_empty()));
        // SHDR (SM 4.0) is read too.
        let mut p40 = p.clone();
        p40[0] = 0x0001_0040;
        assert_eq!(bindings(&container_parts(&[(b"SHDR", &p40[..])])).map(|b| b.len()), Some(7));
    }

    #[test]
    fn dxbc_bindings_malformed() {
        use crate::sig::{class_bindings_rdef_decl, Class};
        let good = vs50();
        assert!(bindings(&container(b"SHEX", &good)).is_some());
        // Each broken declaration (replacing t0's, at dwords 13..17 of the program) makes the whole shader
        // unknown: None, which RT_COMPRESS and RR_NARROW take as "reads anything".
        let t0_at = 2 + 4 + 4 + 3;
        assert_eq!(good[t0_at] & 0x7ff, 88);
        let broken: Vec<(&str, Box<dyn Fn(&mut Vec<u32>)>)> = vec![
            ("operand type UAV in dcl_resource", Box::new(|p: &mut Vec<u32>| p[t0_at + 1] = op1(30))),
            ("operand type input", Box::new(|p: &mut Vec<u32>| p[t0_at + 1] = op1(1))),
            ("2-D index", Box::new(|p: &mut Vec<u32>| p[t0_at + 1] = (7 << 12) | (2 << 20))),
            ("0-D", Box::new(|p: &mut Vec<u32>| p[t0_at + 1] = 7 << 12)),
            ("relative index", Box::new(|p: &mut Vec<u32>| p[t0_at + 1] = op1(7) | (2 << 22))),
            ("immediate + relative", Box::new(|p: &mut Vec<u32>| p[t0_at + 1] = op1(7) | (3 << 22))),
            ("index outside the instruction", Box::new(|p: &mut Vec<u32>| p[t0_at] = 88 | (2 << 24) | (p[t0_at] & 0xff_ffff))),
            ("length 0", Box::new(|p: &mut Vec<u32>| p[t0_at] &= 0x00ff_ffff)),
            ("length past the end", Box::new(|p: &mut Vec<u32>| {
                let n = p.len();
                p[n - 1] = 62 | (3 << 24);
            })),
            ("SM 5.1", Box::new(|p: &mut Vec<u32>| p[0] = 0x0001_0051)),
            ("SM 6", Box::new(|p: &mut Vec<u32>| p[0] = 0x0001_0060)),
            ("class linkage (dcl_interface)", Box::new(|p: &mut Vec<u32>| {
                let n = p.len();
                p.splice(n - 1..n - 1, ins(146, 4));
                p[1] += 4;
            })),
            ("class linkage (interface_call)", Box::new(|p: &mut Vec<u32>| {
                let n = p.len();
                p.splice(n - 1..n - 1, ins(120, 4));
                p[1] += 4;
            })),
            ("truncated", Box::new(|p: &mut Vec<u32>| p.truncate(t0_at + 2))),
        ];
        for (what, f) in broken {
            let mut p = good.clone();
            f(&mut p);
            let c = container(b"SHEX", &p);
            assert!(bindings(&c).is_none(), "{what}");
            assert!(class_bindings_rdef_decl(&c, Class::Srv, true).is_none(), "{what}");
            assert!(class_bindings_rdef_decl(&c, Class::Cbv, true).is_none(), "{what}");
        }
        // A program length shorter than the declarations: the walk doesn't end on it.
        let mut short = good.clone();
        short[1] = (t0_at + 2) as u32;
        assert!(bindings(&container(b"SHEX", &short)).is_none());
        // Not SM 4/5 bytecode: DXIL, PSV0 present, no code part.
        assert!(bindings(&container(b"DXIL", &good)).is_none());
        assert!(bindings(&container_parts(&[(b"PSV0", &[0u32, 0][..]), (b"SHEX", &good[..])])).is_none());
        assert!(bindings(&container(b"ISGN", &good)).is_none());
    }
}
