// SPDX-License-Identifier: LGPL-3.0-or-later
//! What a DXIL shader actually does with UAVs, from its LLVM bitcode.
//!
//! The PSV0 resource bindings say which UAVs a shader *declares*; a declared UAV may only be read.
//! DXIL reaches UAVs only through `dx.op.*` calls, and dxc keeps a declaration only for the ops a
//! module calls, one function per op class and overload (`dx.op.bufferStore.f32`). So the names of
//! the functions the module declares tell whether it can write a UAV: a store, an atomic, a counter
//! update or a sampler-feedback write. Handles from the descriptor heap (SM 6.6) go through the same
//! ops. The names are read from the module-level value symbol table; function bodies, constants and
//! metadata are skipped by their block lengths, so a scan reads a few hundred bytes.
//!
//! Anything this reader doesn't understand returns None, which callers take as "writes".

/// Op classes that write UAV memory. Matched by name; also anything containing "store", "atomic",
/// "counter" or "feedback" that isn't a known output store, so a future op class errs on "writes".
const OUTPUT_STORES: &[&str] = &["storeoutput", "storepatchconstant", "storevertexoutput", "storeprimitiveoutput"];

fn op_class_writes(class: &str) -> bool {
    let c = class.to_ascii_lowercase();
    if OUTPUT_STORES.contains(&c.as_str()) {
        return false;
    }
    c.contains("store") || c.contains("atomic") || c.contains("counter") || c.contains("feedback")
}

/// Some(true) if the DXIL container's module calls an op that writes UAVs, Some(false) if it can't,
/// None if there is no DXIL part or its bitcode can't be read.
pub fn writes_uavs(container: &[u8]) -> Option<bool> {
    let names = function_names(container)?;
    Some(names.iter().any(|n| n.strip_prefix(b"dx.op.").is_some_and(|rest| {
        let class = rest.split(|&b| b == b'.').next().unwrap_or(rest);
        op_class_writes(&String::from_utf8_lossy(class))
    })))
}

/// The names in the module-level value symbol table of the container's DXIL part.
pub fn function_names(container: &[u8]) -> Option<Vec<Vec<u8>>> {
    let part = crate::dxilconv::find_part(container, b"DXIL")?;
    // DxilProgramHeader: version, size in dwords; DxilBitcodeHeader: 'DXIL', version, offset, size.
    let rd = |o: usize| -> Option<u32> { part.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())) };
    if part.get(8..12)? != b"DXIL" {
        return None;
    }
    let off = 8 + rd(16)? as usize;
    let size = rd(20)? as usize;
    let bc = part.get(off..off.checked_add(size)?)?;
    if bc.get(0..4)? != [0x42, 0x43, 0xc0, 0xde] {
        return None;
    }
    let mut r = Reader { data: bc, pos: 32, blockinfo: Vec::new() };
    let mut names = Vec::new();
    let mut found_vst = false;
    // Top level: abbreviation width 2; the module block (8) holds everything.
    while r.pos + 32 <= bc.len() * 8 {
        let id = r.fixed(2)?;
        if id != ENTER_SUBBLOCK {
            return None;
        }
        let (block, width, end) = r.enter()?;
        if block != MODULE_BLOCK {
            r.pos = end;
            continue;
        }
        r.module(width, end, &mut names, &mut found_vst)?;
        return found_vst.then_some(names);
    }
    None
}

const END_BLOCK: u64 = 0;
const ENTER_SUBBLOCK: u64 = 1;
const DEFINE_ABBREV: u64 = 2;
const UNABBREV_RECORD: u64 = 3;
const BLOCKINFO_BLOCK: u64 = 0;
const MODULE_BLOCK: u64 = 8;
const VALUE_SYMTAB_BLOCK: u64 = 14;

#[derive(Clone, Debug)]
enum Op {
    Literal(u64),
    Fixed(u32),
    Vbr(u32),
    Array,
    Char6,
    Blob,
}

type Abbrev = Vec<Op>;

struct Reader<'a> {
    data: &'a [u8],
    /// Bit position.
    pos: usize,
    /// BLOCKINFO abbreviations per block id.
    blockinfo: Vec<(u64, Vec<Abbrev>)>,
}

impl Reader<'_> {
    fn fixed(&mut self, n: u32) -> Option<u64> {
        if n == 0 {
            return Some(0);
        }
        if n > 64 || self.pos + n as usize > self.data.len() * 8 {
            return None;
        }
        let mut v = 0u64;
        for i in 0..n as usize {
            let p = self.pos + i;
            let bit = (self.data[p / 8] >> (p % 8)) & 1;
            v |= (bit as u64) << i;
        }
        self.pos += n as usize;
        Some(v)
    }

    fn vbr(&mut self, n: u32) -> Option<u64> {
        if n < 2 || n > 32 {
            return None;
        }
        let hi = 1u64 << (n - 1);
        let mut v = 0u64;
        let mut shift = 0u32;
        loop {
            let piece = self.fixed(n)?;
            if shift >= 64 {
                return None;
            }
            v |= (piece & (hi - 1)) << shift;
            if piece & hi == 0 {
                return Some(v);
            }
            shift += n - 1;
        }
    }

    fn align32(&mut self) -> Option<()> {
        self.pos = self.pos.checked_add(31)? & !31;
        (self.pos <= self.data.len() * 8).then_some(())
    }

    /// After ENTER_SUBBLOCK: (block id, abbreviation width, bit position of the block's end).
    fn enter(&mut self) -> Option<(u64, u32, usize)> {
        let block = self.vbr(8)?;
        let width = self.vbr(4)? as u32;
        self.align32()?;
        let words = self.fixed(32)? as usize;
        let end = self.pos.checked_add(words.checked_mul(32)?)?;
        if end > self.data.len() * 8 || width == 0 || width > 32 {
            return None;
        }
        Some((block, width, end))
    }

    fn define_abbrev(&mut self) -> Option<Abbrev> {
        let n = self.vbr(5)?;
        let mut ops = Vec::with_capacity(n as usize);
        let mut i = 0;
        while i < n {
            if self.fixed(1)? == 1 {
                ops.push(Op::Literal(self.vbr(8)?));
            } else {
                ops.push(match self.fixed(3)? {
                    1 => match self.vbr(5)? as u32 {
                        0 => Op::Literal(0),
                        w => Op::Fixed(w),
                    },
                    2 => match self.vbr(5)? as u32 {
                        0 => Op::Literal(0),
                        w => Op::Vbr(w),
                    },
                    3 => Op::Array,
                    4 => Op::Char6,
                    5 => Op::Blob,
                    _ => return None,
                });
            }
            i += 1;
        }
        Some(ops)
    }

    fn scalar(&mut self, op: &Op) -> Option<u64> {
        match *op {
            Op::Literal(v) => Some(v),
            Op::Fixed(w) => self.fixed(w),
            Op::Vbr(w) => self.vbr(w),
            Op::Char6 => {
                const T: &[u8; 64] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._";
                Some(T[self.fixed(6)? as usize] as u64)
            }
            Op::Array | Op::Blob => None,
        }
    }

    /// A record: (code, operands). `abbrevs` are the block's (BLOCKINFO ones first).
    fn record(&mut self, id: u64, abbrevs: &[Abbrev]) -> Option<(u64, Vec<u64>)> {
        if id == UNABBREV_RECORD {
            let code = self.vbr(6)?;
            let n = self.vbr(6)?;
            let mut v = Vec::with_capacity(n.min(4096) as usize);
            for _ in 0..n {
                v.push(self.vbr(6)?);
            }
            return Some((code, v));
        }
        let a = abbrevs.get((id - 4) as usize)?;
        let mut vals = Vec::new();
        let mut i = 0;
        while i < a.len() {
            match &a[i] {
                Op::Array => {
                    let elt = a.get(i + 1)?;
                    let n = self.vbr(6)?;
                    for _ in 0..n {
                        vals.push(self.scalar(elt)?);
                    }
                    i += 2;
                    continue;
                }
                Op::Blob => {
                    let n = self.vbr(6)? as usize;
                    self.align32()?;
                    for _ in 0..n {
                        vals.push(self.fixed(8)?);
                    }
                    self.align32()?;
                }
                op => vals.push(self.scalar(op)?),
            }
            i += 1;
        }
        if vals.is_empty() {
            return None;
        }
        let code = vals.remove(0);
        Some((code, vals))
    }

    fn inherited(&self, block: u64) -> Vec<Abbrev> {
        self.blockinfo.iter().find(|(b, _)| *b == block).map(|(_, a)| a.clone()).unwrap_or_default()
    }

    fn module(&mut self, width: u32, end: usize, names: &mut Vec<Vec<u8>>, found_vst: &mut bool) -> Option<()> {
        let mut abbrevs = self.inherited(MODULE_BLOCK);
        while self.pos < end {
            match self.fixed(width)? {
                END_BLOCK => {
                    self.align32()?;
                    return Some(());
                }
                ENTER_SUBBLOCK => {
                    let (block, w, e) = self.enter()?;
                    match block {
                        BLOCKINFO_BLOCK => self.blockinfo_block(w, e)?,
                        VALUE_SYMTAB_BLOCK => {
                            *found_vst = true;
                            self.symtab(w, e, names)?;
                        }
                        _ => self.pos = e,
                    }
                }
                DEFINE_ABBREV => {
                    let a = self.define_abbrev()?;
                    abbrevs.push(a);
                }
                id => {
                    self.record(id, &abbrevs)?;
                }
            }
        }
        None
    }

    fn blockinfo_block(&mut self, width: u32, end: usize) -> Option<()> {
        let mut cur: Option<u64> = None;
        while self.pos < end {
            match self.fixed(width)? {
                END_BLOCK => {
                    self.align32()?;
                    return Some(());
                }
                ENTER_SUBBLOCK => {
                    let (_, _, e) = self.enter()?;
                    self.pos = e;
                }
                DEFINE_ABBREV => {
                    let a = self.define_abbrev()?;
                    let b = cur?;
                    match self.blockinfo.iter_mut().find(|(x, _)| *x == b) {
                        Some((_, v)) => v.push(a),
                        None => self.blockinfo.push((b, vec![a])),
                    }
                }
                id => {
                    // SETBID (1); BLOCKNAME/SETRECORDNAME are ignored.
                    let (code, ops) = self.record(id, &[])?;
                    if code == 1 {
                        cur = Some(*ops.first()?);
                    }
                }
            }
        }
        None
    }

    fn symtab(&mut self, width: u32, end: usize, names: &mut Vec<Vec<u8>>) -> Option<()> {
        let mut abbrevs = self.inherited(VALUE_SYMTAB_BLOCK);
        while self.pos < end {
            match self.fixed(width)? {
                END_BLOCK => {
                    self.align32()?;
                    return Some(());
                }
                ENTER_SUBBLOCK => {
                    let (_, _, e) = self.enter()?;
                    self.pos = e;
                }
                DEFINE_ABBREV => {
                    let a = self.define_abbrev()?;
                    abbrevs.push(a);
                }
                id => {
                    let (code, ops) = self.record(id, &abbrevs)?;
                    // VST_ENTRY [valueid, name...], VST_FNENTRY [valueid, offset, name...].
                    let skip = match code {
                        1 => 1,
                        3 => 2,
                        _ => continue,
                    };
                    let name: Option<Vec<u8>> = ops.get(skip..)?.iter().map(|&c| u8::try_from(c).ok()).collect();
                    names.push(name?);
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vs(body: &str, decls: &str) -> Vec<u8> {
        let src = format!("{decls}\nfloat4 main(uint id : SV_VertexID) : SV_Position {{ {body} }}");
        crate::dxc::compile(&src, "vs_6_6").expect("dxc")
    }

    #[test]
    fn scans_uav_writes() {
        if crate::dxc::compile("float4 main() : SV_Position { return 0; }", "vs_6_0").is_err() {
            eprintln!("dxc unavailable; skipped");
            return;
        }
        // No UAV at all.
        let plain = vs("return float4(id, 0, 0, 1);", "");
        assert_eq!(writes_uavs(&plain), Some(false));
        assert!(function_names(&plain).unwrap().iter().any(|n| n.starts_with(b"dx.op.")));
        // Declared and read, never written.
        let read = vs("return u[id];", "RWStructuredBuffer<float4> u : register(u0);");
        assert_eq!(writes_uavs(&read), Some(false));
        assert!(crate::sig::accesses_uavs(&read) && !crate::sig::writes_uavs(&read), "declared, not written");
        // Typed store, raw store, atomics, counter, texture store, heap-indexed store.
        for (decl, body) in [
            ("RWBuffer<float> u : register(u0);", "u[id] = 1; return 0;"),
            ("RWStructuredBuffer<float4> u : register(u0);", "u[id] = 1; return 0;"),
            ("RWByteAddressBuffer u : register(u0);", "u.Store(id * 4, id); return 0;"),
            ("RWByteAddressBuffer u : register(u0);", "uint o; u.InterlockedAdd(0, 1, o); return o;"),
            ("RWByteAddressBuffer u : register(u0);", "uint o; u.InterlockedCompareExchange(0, 1, 2, o); return o;"),
            ("RWStructuredBuffer<uint> u : register(u0);", "return u.IncrementCounter();"),
            ("RWTexture2D<float4> u : register(u0);", "u[uint2(id, 0)] = 1; return 0;"),
            ("", "RWStructuredBuffer<float4> u = ResourceDescriptorHeap[id]; u[0] = 1; return 0;"),
        ] {
            let c = vs(body, decl);
            assert_eq!(writes_uavs(&c), Some(true), "{decl} {body}");
        }
        // Heap-indexed read only.
        let heap_read = vs("RWStructuredBuffer<float4> u = ResourceDescriptorHeap[id]; return u[0];", "");
        assert_eq!(writes_uavs(&heap_read), Some(false));
        // Garbage: unknown.
        // (Every module: dxc also puts one in its STAT part.)
        let mut bad = plain.clone();
        let at: Vec<usize> = bad.windows(4).enumerate().filter(|(_, w)| *w == b"BC\xc0\xde").map(|(i, _)| i).collect();
        for part in at {
            for b in &mut bad[part + 4..part + 64] {
                *b = 0xff;
            }
        }
        assert_ne!(writes_uavs(&bad), Some(false));
        assert_eq!(writes_uavs(b"DXBC"), None);
    }
}
