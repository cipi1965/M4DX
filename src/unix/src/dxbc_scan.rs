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
}
