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

/// dcl_resource, dcl_resource_raw, dcl_resource_structured.
const DCL_SRV: [u32; 3] = [88, 161, 162];
/// Operand types: a shader resource view (t#), an unordered access view (u#).
const OPERAND_RESOURCE: u32 = 7;
const OPERAND_UAV: u32 = 30;

/// The SRV and UAV registers SM 4.x / 5.0 bytecode declares (space 0, one register each): such a shader can
/// access no other (no arrays of resources before SM 5.1, no descriptor-heap indexing). For bytecode whose RDEF
/// was stripped (Hellblade's compute shaders). None for anything else, SM 5.1 (range declarations with spaces)
/// included, or a declaration whose operand isn't a plain immediate register.
pub fn bindings(container: &[u8]) -> Option<Vec<crate::sig::Binding>> {
    use crate::dxilconv::find_part;
    use crate::sig::{Binding, Class};
    if find_part(container, b"DXIL").is_some() || find_part(container, b"PSV0").is_some() {
        return None;
    }
    let code = find_part(container, b"SHEX").or_else(|| find_part(container, b"SHDR"))?;
    let rd = |i: usize| -> Option<u32> { code.get(i * 4..i * 4 + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())) };
    let version = rd(0)?;
    let (major, minor) = ((version >> 4) & 0xf, version & 0xf);
    if major > 5 || (major == 5 && minor != 0) {
        return None;
    }
    let total = (rd(1)? as usize).min(code.len() / 4);
    let mut i = 2;
    let mut v = Vec::new();
    while i < total {
        let tok = rd(i)?;
        let op = tok & 0x7ff;
        let len = if op == CUSTOMDATA { rd(i + 1)? as usize } else { ((tok >> 24) & 0x7f) as usize };
        if len == 0 {
            return None;
        }
        let class = if DCL_SRV.contains(&op) {
            Some((Class::Srv, OPERAND_RESOURCE))
        } else if DCL_UAV.contains(&op) {
            Some((Class::Uav, OPERAND_UAV))
        } else {
            None
        };
        if let Some((class, want)) = class {
            // Extended opcode tokens, then the operand token (and its extended tokens), then the register index.
            let mut j = i + 1;
            let mut t = tok;
            while t & 0x8000_0000 != 0 {
                t = rd(j)?;
                j += 1;
            }
            let operand = rd(j)?;
            j += 1;
            let mut t = operand;
            while t & 0x8000_0000 != 0 {
                t = rd(j)?;
                j += 1;
            }
            let (ty, dim, rep) = ((operand >> 12) & 0xff, (operand >> 20) & 3, (operand >> 22) & 7);
            if ty != want || dim != 1 || rep != 0 || j >= i + len {
                return None;
            }
            let reg = rd(j)?;
            v.push(Binding { class, space: 0, lower: reg, upper: reg });
        }
        i += len;
    }
    if i != total {
        return None;
    }
    Some(v)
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

    #[test]
    fn dxbc_decl_bindings() {
        use crate::sig::Class;
        // cs_5_0: dcl_resource_texture2d t3 (88: opcode, operand type 7 1D immediate, register, return type),
        // dcl_resource_structured t5 (162), dcl_uav_typed u1 (156), dcl_constantbuffer cb0 (89, not a binding here).
        let t = |r: u32| vec![(7 << 12) | (1 << 20), r];
        let u = |r: u32| vec![(30 << 12) | (1 << 20), r];
        let decl = |op: u32, operand: Vec<u32>, extra: u32| {
            let mut v = vec![op | ((1 + operand.len() as u32 + extra) << 24)];
            v.extend(operand);
            v.extend(std::iter::repeat_n(0, extra as usize));
            v
        };
        let mut p = program(&[decl(88, t(3), 1), decl(162, t(5), 1), decl(156, u(1), 1), decl(89, vec![(8 << 12) | (2 << 20), 0, 4], 0), ins(62, 1)]);
        p[0] = 0x0005_0050;
        let b = bindings(&container(b"SHEX", &p)).unwrap();
        let got: Vec<(bool, u32)> = b.iter().map(|b| (b.class == Class::Uav, b.lower)).collect();
        assert_eq!(got, vec![(false, 3), (false, 5), (true, 1)]);
        // SM 5.1: unknown.
        p[0] = 0x0005_0051;
        assert!(bindings(&container(b"SHEX", &p)).is_none());
        // A declaration whose operand isn't a 1D immediate register: unknown.
        let q = program(&[decl(88, vec![(7 << 12) | (3 << 20), 0, 0, 0], 1), ins(62, 1)]);
        assert!(bindings(&container(b"SHEX", &q)).is_none());
    }
}
