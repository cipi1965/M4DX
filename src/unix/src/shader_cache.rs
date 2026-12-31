// SPDX-License-Identifier: LGPL-3.0-or-later
//! On-disk cache of MSC conversions. HZD converts ~71k shaders while loading a save (1,649 s of CPU on
//! an M2 Pro); with the cache, later loads only read files.
//!
//! Key: FNV-1a 128 over a format tag, the converters' identity, the compatibility
//! flags, the conversion options, the root signature's hash and the DXIL. Value: one file per key under
//! `M4DX_SHADER_CACHE` (default `~/Library/Caches/M4DX/msc`; `0` disables), written atomically.
//! Conversions that synthesize a stage-in function (vertex shaders of emulated pipelines) are not cached.
//!
//! The converters are named by their content (cache_id.rs), so copies of the same dylibs (another worktree,
//! a launcher update, a staged FEX build) share their entries; `M4DX_CACHE_ID=path` goes back to path, size and
//! mtime. Entries are stored under `<cache>/<identity>/xx/`, one directory per converter pair:
//! `<msc>-<dxilconv>` for keys over application bytecode, `<msc>-dxil` for keys over DXIL. The directory's
//! `identity` file says which converters those are; its mtime is the last start that used it.
//! An entry missing there but present under its old key (this process's converter paths, plus those of the
//! copies listed in `M4DX_CACHE_LEGACY`, `:`-separated dylib paths) is hard-linked over: no data is copied,
//! and the old layout can be deleted afterwards without losing it (tools/shader-cache.py).
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::msc::{Converted, DsInfo, GsInfo, HsInfo};

/// Leads every value and the keys of the path-and-mtime layout.
const FORMAT: &[u8] = b"m4dx-msc-cache-1";
/// Leads the keys of the content layout (the values are the same, so an entry can be linked over).
const FORMAT_CONTENT: &[u8] = b"m4dx-msc-key-2";

/// A cache entry's key.
#[derive(Clone, Debug, PartialEq)]
pub struct Key {
    /// Also the key of the in-memory memo of converted stages (pipeline.rs).
    pub id: u128,
    /// The content layout's directory; None = the path-and-mtime layout.
    dir: Option<&'static str>,
    /// Content layout: what the old keys hash after the converters' identity.
    tail: Vec<u8>,
    pre: bool,
}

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

/// Path, size and mtime of a dylib: its identity in the path-and-mtime layout.
pub fn path_identity(path: &Path) -> Vec<u8> {
    let mut v = path.to_string_lossy().as_bytes().to_vec();
    if let Ok(md) = std::fs::metadata(path) {
        v.extend_from_slice(&md.len().to_le_bytes());
        if let Ok(t) = md.modified().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).map_err(std::io::Error::other)) {
            v.extend_from_slice(&t.as_nanos().to_le_bytes());
        }
    }
    v
}

/// Identity of the loaded MSC dylib, so a different converter never reads another's output.
fn msc_identity() -> &'static [u8] {
    static ID: OnceLock<Vec<u8>> = OnceLock::new();
    ID.get_or_init(|| crate::msc::get().map_or(Vec::new(), |m| path_identity(&m.path)))
}

/// The converters of the content layout, for one kind of key.
struct Content {
    dir: &'static str,
    /// FNV state after the format tag and the converters' content identity.
    start: u128,
    /// The same for each old identity whose entries may be linked over.
    legacy: Vec<u128>,
}

/// M4DX_CACHE_ID: `content` (default) or `path`.
pub fn by_content() -> bool {
    std::env::var("M4DX_CACHE_ID").map_or(true, |v| v != "path")
}

/// The FNV state every key starts from.
fn start(format: &[u8], pre: bool, msc: &[u8], dxilconv: &[u8]) -> u128 {
    let mut h = Fnv128::new();
    h.field(format);
    if pre {
        h.field(b"pre-rewrite").field(msc).field(dxilconv);
    } else {
        h.field(msc);
    }
    h.finish()
}

/// The converters' content identities; None = the path-and-mtime layout (M4DX_CACHE_ID=path).
fn content(pre: bool) -> Option<&'static Content> {
    static C: [OnceLock<Option<Content>>; 2] = [const { OnceLock::new() }; 2];
    C[pre as usize]
        .get_or_init(|| {
            let base = by_content().then(dir)??;
            let msc = &crate::msc::get().ok()?.path;
            let msc_id = crate::cache_id::of(msc);
            let conv = if pre { crate::dxilconv::path() } else { None };
            let conv_id = conv.map(crate::cache_id::of);
            let (Some(msc_id), false) = (msc_id, matches!(conv_id, Some(None))) else {
                eprintln!("m4dx: shader cache: can't read the converters' identity; keys stay on path and mtime");
                return None;
            };
            let conv_id = conv_id.flatten().unwrap_or_default();
            // Copies of the same converters whose old entries can be used too.
            let (mut mscs, mut convs) = (vec![msc.clone()], vec![conv.map(Path::to_path_buf)]);
            for p in std::env::var("M4DX_CACHE_LEGACY").unwrap_or_default().split(':').filter(|p| !p.is_empty()).map(PathBuf::from) {
                match crate::cache_id::of(&p) {
                    Some(i) if i == msc_id && !mscs.contains(&p) => mscs.push(p),
                    Some(i) if pre && i == conv_id && !convs.contains(&Some(p.clone())) => convs.push(Some(p)),
                    _ => {}
                }
            }
            let legacy = mscs
                .iter()
                .flat_map(|m| convs.iter().map(move |c| start(FORMAT, pre, &path_identity(m), &c.as_deref().map_or(Vec::new(), path_identity))))
                .collect();
            let name = dir_name(&msc_id, pre.then_some(conv_id.as_str()));
            note_use(&base.join(&name), &msc_id, msc, &conv_id, conv);
            eprintln!("m4dx: shader cache: {name} (converter content)");
            Some(Content { start: start(FORMAT_CONTENT, pre, msc_id.as_bytes(), conv_id.as_bytes()), dir: Box::leak(name.into_boxed_str()), legacy })
        })
        .as_ref()
}

/// The content layout's directory name for a converter pair (tools/shader-cache.py computes the same).
fn dir_name(msc: &str, dxilconv: Option<&str>) -> String {
    let tag = |s: &str| format!("{:012x}", Fnv128::new().bytes(s.as_bytes()).finish() & 0xffff_ffff_ffff);
    match dxilconv {
        Some("") => format!("{}-none", tag(msc)),
        Some(d) => format!("{}-{}", tag(msc), tag(d)),
        None => format!("{}-dxil", tag(msc)),
    }
}

/// Writes the directory's `identity` file (its mtime tells the cleanup tool when it was last used).
fn note_use(d: &Path, msc_id: &str, msc: &Path, conv_id: &str, conv: Option<&Path>) {
    let conv = conv.map_or(String::new(), |c| c.display().to_string());
    let text = format!("msc {msc_id}\ndxilconv {conv_id}\nmsc_path {}\ndxilconv_path {conv}\n", msc.display());
    let tmp = d.join(format!(".identity-{}", std::process::id()));
    let _ = std::fs::create_dir_all(d).and_then(|_| std::fs::write(&tmp, text)).and_then(|_| std::fs::rename(&tmp, d.join("identity")));
}

fn make_key(pre: bool, tail: Vec<u8>, old_start: impl FnOnce() -> u128) -> Key {
    match content(pre) {
        Some(c) => Key { id: Fnv128(c.start).bytes(&tail).finish(), dir: Some(c.dir), tail, pre },
        None => Key { id: Fnv128(old_start()).bytes(&tail).finish(), dir: None, tail: Vec::new(), pre },
    }
}

/// Fields as `Fnv128::field` hashes them, collected.
#[derive(Default)]
struct Tail(Vec<u8>);
impl Tail {
    fn field(&mut self, b: &[u8]) -> &mut Self {
        self.0.extend_from_slice(&(b.len() as u64).to_le_bytes());
        self.0.extend_from_slice(b);
        self
    }
}

#[allow(clippy::too_many_arguments)]
pub fn key(dxil: &[u8], root_sig_hash: u64, flags: u32, int_rt_mask: u8, dual_source: bool, emulation: Option<u32>, sample_mask: Option<u32>) -> Option<Key> {
    dir()?;
    let mut t = Tail(Vec::with_capacity(dxil.len() + 96));
    t.field(&flags.to_le_bytes()).field(&[int_rt_mask, dual_source as u8]);
    t.field(&emulation.map_or(u64::MAX, |t| t as u64).to_le_bytes()).field(&root_sig_hash.to_le_bytes()).field(dxil);
    // Only when set, so the keys of every other shader stay as they were.
    if let Some(m) = sample_mask {
        t.field(b"sample_mask").field(&m.to_le_bytes());
    }
    Some(make_key(false, t.0, || start(FORMAT, false, msc_identity(), &[])))
}

/// M4DX_PSO_CACHE: a key over the application's bytecode (before DXBC conversion and the DXIL
/// rewrites) and everything those depend on, so a hit skips them too (~0.4 ms per shader).
pub fn key_pre(code: &[u8], root_sig_hash: u64, rewrite_flags: u32, roots: &[[u32; 3]], o: &crate::msc::Options) -> Option<Key> {
    dir()?;
    let mut t = Tail::default();
    t.field(&crate::msc::compat_flags().to_le_bytes()).field(&rewrite_flags.to_le_bytes());
    t.field(&roots.iter().flatten().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>());
    t.field(&[o.int_rt_mask, o.dual_source as u8, o.cull_to_clip as u8]);
    for v in [o.emulation, o.sample_mask, o.rt_samples] {
        t.field(&v.map_or(u64::MAX, |t| t as u64).to_le_bytes());
    }
    t.field(&root_sig_hash.to_le_bytes());
    if let Some(s) = o.stereo {
        t.field(&s.iter().flat_map(|f| f.to_le_bytes()).collect::<Vec<u8>>());
    }
    if o.target_sign != 0 {
        t.field(b"target_sign").field(&[o.target_sign]);
    }
    // The bytecode through SipHash (pso_cache::library_id): byte-wise FNV-128 over ~20 KB per shader
    // was a third of a warm PSO creation.
    t.field(&crate::pso_cache::library_id(code, "").to_le_bytes());
    Some(make_key(true, t.0, || start(FORMAT, true, msc_identity(), crate::dxilconv::identity())))
}

fn path(base: &Path, dir: Option<&str>, id: u128) -> PathBuf {
    let k = format!("{id:032x}");
    let d = dir.map_or(base.to_path_buf(), |d| base.join(d));
    d.join(&k[..2]).join(&k[2..])
}

/// The entry of `key`, from its own place or linked over from the old layout (`legacy`: the FNV states of
/// the old identities).
fn load_from(base: &Path, key: &Key, legacy: &[u128]) -> Option<Converted> {
    let p = path(base, key.dir, key.id);
    if let Ok(data) = std::fs::read(&p) {
        return parse(&data);
    }
    for &l in legacy {
        let old = path(base, None, Fnv128(l).bytes(&key.tail).finish());
        if let Some(c) = std::fs::read(&old).ok().and_then(|d| parse(&d)) {
            // Fails when another thread was first, or on another file system: the old entry still serves.
            let _ = std::fs::create_dir_all(p.parent()?).and_then(|_| std::fs::hard_link(&old, &p));
            crate::stats::count(crate::stats::MSC_CACHE_LINKED, 1);
            return Some(c);
        }
    }
    None
}

pub fn load(key: &Key) -> Option<Converted> {
    let legacy = if key.dir.is_some() { content(key.pre).map_or(&[][..], |c| &c.legacy) } else { &[] };
    load_from(dir()?, key, legacy)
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

fn parse(data: &[u8]) -> Option<Converted> {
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

pub fn store(key: &Key, c: &Converted) {
    if let Some(d) = dir() {
        store_to(d, key, c);
    }
}

fn store_to(base: &Path, key: &Key, c: &Converted) {
    if c.stage_in.is_some() {
        return;
    }
    let p = path(base, key.dir, key.id);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache_id::tests::{temp, thin};

    fn conv(tag: u8) -> Converted {
        Converted {
            metallib: vec![tag; 100],
            stage: 1 as _,
            entry_point: "main".into(),
            reflection_json: "{}".into(),
            tg_size: [1, 2, 3],
            stage_in: None,
            vs_output_size: 0,
            gs: None,
            hs: None,
            ds: None,
        }
    }

    /// The path-and-mtime layout's keys stay what they were (FNV over length-prefixed fields, identity first).
    #[test]
    fn old_keys_unchanged() {
        let mut h = Fnv128::new();
        h.field(FORMAT).field(b"pre-rewrite").field(b"msc").field(b"conv").field(&[1, 2]).field(&[3]);
        let mut t = Tail::default();
        t.field(&[1, 2]).field(&[3]);
        assert_eq!(h.finish(), Fnv128(start(FORMAT, true, b"msc", b"conv")).bytes(&t.0).finish());
        let mut h = Fnv128::new();
        h.field(FORMAT).field(b"msc").field(&[1, 2]).field(&[3]);
        assert_eq!(h.finish(), Fnv128(start(FORMAT, false, b"msc", b"")).bytes(&t.0).finish());
    }

    /// Two copies of a converter give the same directory and key, another build gives another.
    #[test]
    fn content_keys_follow_the_converter() {
        let d = temp("content-key");
        let put = |name: &str, uuid: u8| {
            let p = d.join(name);
            std::fs::write(&p, thin(0x100_0007, Some([uuid; 16]), 32)).unwrap();
            p
        };
        let (msc, a, b, c) = (put("msc", 9), put("a", 1), put("b", 1), put("c", 2));
        let id = |p: &Path| crate::cache_id::of(p).unwrap();
        let key = |conv: &Path| {
            let s = start(FORMAT_CONTENT, true, id(&msc).as_bytes(), id(conv).as_bytes());
            (dir_name(&id(&msc), Some(&id(conv))), Fnv128(s).bytes(b"tail").finish())
        };
        assert_eq!(key(&a), key(&b));
        assert_ne!(key(&a).0, key(&c).0);
        assert_ne!(key(&a).1, key(&c).1);
        let old = |conv: &Path| Fnv128(start(FORMAT, true, &path_identity(&msc), &path_identity(conv))).bytes(b"tail").finish();
        assert_ne!(old(&a), old(&b));
        // tools/shader-cache.py has the same constants in its self-test.
        assert_eq!(dir_name("1:2-3", Some("4:5-6")), "be3646e4384c-b56dbe6a6061");
        assert_eq!(dir_name("1:2-3", None), "be3646e4384c-dxil");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// An entry of the old layout is linked over once, without copying it, and then found by the new key alone.
    #[test]
    fn old_entries_are_linked_over() {
        use std::os::unix::fs::MetadataExt;
        let d = temp("cache-link");
        let (legacy_a, legacy_b) = (start(FORMAT, true, b"msc", b"copy-a"), start(FORMAT, true, b"msc", b"copy-b"));
        let tail = b"shader".to_vec();
        let old = Key { id: Fnv128(legacy_b).bytes(&tail).finish(), dir: None, tail: Vec::new(), pre: true };
        store_to(&d, &old, &conv(7));
        let new = Key { id: 42 << 120, dir: Some("m-d"), tail, pre: true };
        assert!(load_from(&d, &new, &[]).is_none());
        assert!(load_from(&d, &new, &[legacy_a]).is_none());
        assert_eq!(load_from(&d, &new, &[legacy_a, legacy_b]).unwrap().metallib, vec![7; 100]);
        let p = path(&d, new.dir, new.id);
        assert!(p.starts_with(d.join("m-d/2a")));
        let (o, n) = (std::fs::metadata(path(&d, None, old.id)).unwrap(), std::fs::metadata(&p).unwrap());
        assert_eq!((o.ino(), o.nlink()), (n.ino(), 2));
        // The old name can go; storing again replaces the entry instead of writing into it.
        std::fs::remove_file(path(&d, None, old.id)).unwrap();
        assert_eq!(load_from(&d, &new, &[]).unwrap().tg_size, [1, 2, 3]);
        store_to(&d, &new, &conv(8));
        assert_eq!(load_from(&d, &new, &[]).unwrap().metallib, vec![8; 100]);
        // A damaged entry is a miss.
        std::fs::write(&p, b"m4dx-msc-cache-1 cut").unwrap();
        assert!(load_from(&d, &new, &[]).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }
}
