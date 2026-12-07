// SPDX-License-Identifier: LGPL-3.0-or-later
//! On-disk cache of MSC conversions. HZD converts ~71k shaders while loading a save (1,649 s of CPU on
//! an M2 Pro); with the cache, later loads only read files.
//!
//! Key: FNV-1a 128 over a format tag, the MSC dylib's identity (path, size, mtime), the compatibility
//! flags, the conversion options, the root signature's hash and the DXIL. Value: one file per key under
//! `M4DX_SHADER_CACHE` (default `~/Library/Caches/M4DX/msc`; `0` disables), written atomically.
//! Conversions that synthesize a stage-in function (vertex shaders of emulated pipelines) are not cached.
use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;

use crate::msc::{Converted, DsInfo, GsInfo, HsInfo};

const FORMAT: &[u8] = b"m4dx-msc-cache-1";

pub struct Fnv128(pub u128);
impl Fnv128 {
    pub fn new() -> Self {
        Fnv128(0x6c62272e07bb014262b821756295c58d)
    }
    pub fn bytes(&mut self, b: &[u8]) -> &mut Self {
        for &x in b {
            self.0 ^= x as u128;
            self.0 = self.0.wrapping_mul(0x0000000001000000000000000000013B);
        }
        self
    }
    /// Length-prefixed, so consecutive fields can't alias.
    pub fn field(&mut self, b: &[u8]) -> &mut Self {
        self.bytes(&(b.len() as u64).to_le_bytes()).bytes(b)
    }
    pub fn finish(&self) -> u128 {
        self.0
    }
}

fn dir() -> Option<&'static PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let d = match std::env::var("M4DX_SHADER_CACHE") {
            Ok(v) if v == "0" => return None,
            Ok(v) if !v.is_empty() => PathBuf::from(v),
            _ => PathBuf::from(std::env::var("HOME").ok()?).join("Library/Caches/M4DX/msc"),
        };
        std::fs::create_dir_all(&d).ok()?;
        Some(d)
    })
    .as_ref()
}

/// Identity of the loaded MSC dylib, so a different converter never reads another's output.
fn msc_identity() -> &'static [u8] {
    static ID: OnceLock<Vec<u8>> = OnceLock::new();
    ID.get_or_init(|| {
        let mut v = Vec::new();
        if let Ok(m) = crate::msc::get() {
            v.extend_from_slice(m.path.to_string_lossy().as_bytes());
            if let Ok(md) = std::fs::metadata(&m.path) {
                v.extend_from_slice(&md.len().to_le_bytes());
                if let Ok(t) = md.modified().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).map_err(std::io::Error::other)) {
                    v.extend_from_slice(&t.as_nanos().to_le_bytes());
                }
            }
        }
        v
    })
}

pub fn key(dxil: &[u8], root_sig_hash: u64, flags: u32, int_rt_mask: u8, dual_source: bool, emulation: Option<u32>, sample_mask: Option<u32>) -> Option<u128> {
    dir()?;
    let mut h = Fnv128::new();
    h.field(FORMAT).field(msc_identity()).field(&flags.to_le_bytes()).field(&[int_rt_mask, dual_source as u8]);
    h.field(&emulation.map_or(u64::MAX, |t| t as u64).to_le_bytes()).field(&root_sig_hash.to_le_bytes()).field(dxil);
    // Only when set, so the keys of every other shader stay as they were.
    if let Some(m) = sample_mask {
        h.field(b"sample_mask").field(&m.to_le_bytes());
    }
    Some(h.finish())
}

/// M4DX_PSO_CACHE: a key over the application's bytecode (before DXBC conversion and the DXIL
/// rewrites) and everything those depend on, so a hit skips them too (~0.4 ms per shader).
pub fn key_pre(code: &[u8], root_sig_hash: u64, rewrite_flags: u32, roots: &[[u32; 3]], o: &crate::msc::Options) -> Option<u128> {
    dir()?;
    let mut h = Fnv128::new();
    h.field(FORMAT).field(b"pre-rewrite").field(msc_identity()).field(crate::dxilconv::identity());
    h.field(&crate::msc::compat_flags().to_le_bytes()).field(&rewrite_flags.to_le_bytes());
    h.field(&roots.iter().flatten().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>());
    h.field(&[o.int_rt_mask, o.dual_source as u8, o.cull_to_clip as u8]);
    for v in [o.emulation, o.sample_mask, o.rt_samples] {
        h.field(&v.map_or(u64::MAX, |t| t as u64).to_le_bytes());
    }
    h.field(&root_sig_hash.to_le_bytes());
    if let Some(s) = o.stereo {
        h.field(&s.iter().flat_map(|f| f.to_le_bytes()).collect::<Vec<u8>>());
    }
    // The bytecode through SipHash (pso_cache::library_id): byte-wise FNV-128 over ~20 KB per shader
    // was a third of a warm PSO creation.
    h.field(&crate::pso_cache::library_id(code, "").to_le_bytes());
    Some(h.finish())
}

fn path(key: u128) -> Option<PathBuf> {
    let k = format!("{key:032x}");
    Some(dir()?.join(&k[..2]).join(&k[2..]))
}

struct Reader<'a>(&'a [u8]);
impl Reader<'_> {
    fn u32(&mut self) -> Option<u32> {
        let (a, b) = self.0.split_at_checked(4)?;
        self.0 = b;
        Some(u32::from_le_bytes(a.try_into().ok()?))
    }
    fn blob(&mut self) -> Option<Vec<u8>> {
        let n = self.u32()? as usize;
        let (a, b) = self.0.split_at_checked(n)?;
        self.0 = b;
        Some(a.to_vec())
    }
}

pub fn load(key: u128) -> Option<Converted> {
    let data = std::fs::read(path(key)?).ok()?;
    let mut r = Reader(data.strip_prefix(FORMAT)?);
    let stage = r.u32()?;
    let tg_size = [r.u32()?, r.u32()?, r.u32()?];
    let vs_output_size = r.u32()?;
    let gs = match r.u32()? {
        0 => None,
        _ => Some(GsInfo { input_primitive: r.u32()?, max_input_primitives_per_mesh_threadgroup: r.u32()?, instance_count: r.u32()? }),
    };
    let hs = match r.u32()? {
        0 => None,
        _ => Some(HsInfo {
            max_patches_per_object_threadgroup: r.u32()?,
            max_object_threads_per_patch: r.u32()?,
            input_control_point_count: r.u32()?,
            output_control_point_count: r.u32()?,
            tessellator_output_primitive: r.u32()?,
            max_tessellation_factor: f32::from_bits(r.u32()?),
        }),
    };
    let ds = match r.u32()? {
        0 => None,
        _ => Some(DsInfo { max_input_prims_per_mesh_threadgroup: r.u32()?, input_control_point_count: r.u32()? }),
    };
    let entry_point = String::from_utf8(r.blob()?).ok()?;
    let reflection_json = String::from_utf8(r.blob()?).ok()?;
    let metallib = r.blob()?;
    if !r.0.is_empty() || metallib.is_empty() {
        return None;
    }
    Some(Converted { metallib, stage: stage as _, entry_point, reflection_json, tg_size, stage_in: None, vs_output_size, gs, hs, ds })
}

pub fn store(key: u128, c: &Converted) {
    if c.stage_in.is_some() {
        return;
    }
    let Some(p) = path(key) else { return };
    let mut v: Vec<u8> = FORMAT.to_vec();
    let mut u = |x: u32| v.extend_from_slice(&x.to_le_bytes());
    u(c.stage as u32);
    c.tg_size.iter().for_each(|&x| u(x));
    u(c.vs_output_size);
    match &c.gs {
        Some(g) => [1, g.input_primitive, g.max_input_primitives_per_mesh_threadgroup, g.instance_count].iter().for_each(|&x| u(x)),
        None => u(0),
    }
    match &c.hs {
        Some(h) => [
            1,
            h.max_patches_per_object_threadgroup,
            h.max_object_threads_per_patch,
            h.input_control_point_count,
            h.output_control_point_count,
            h.tessellator_output_primitive,
            h.max_tessellation_factor.to_bits(),
        ]
        .iter()
        .for_each(|&x| u(x)),
        None => u(0),
    }
    match &c.ds {
        Some(d) => [1, d.max_input_prims_per_mesh_threadgroup, d.input_control_point_count].iter().for_each(|&x| u(x)),
        None => u(0),
    }
    for b in [c.entry_point.as_bytes(), c.reflection_json.as_bytes(), &c.metallib] {
        v.extend_from_slice(&(b.len() as u32).to_le_bytes());
        v.extend_from_slice(b);
    }
    let Some(parent) = p.parent() else { return };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    // Atomic: concurrent converters of the same shader just race to rename identical files.
    let tmp = parent.join(format!(".tmp-{}-{:?}", std::process::id(), std::thread::current().id()));
    let ok = std::fs::File::create(&tmp).and_then(|mut f| f.write_all(&v)).is_ok();
    if !ok || std::fs::rename(&tmp, &p).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}
