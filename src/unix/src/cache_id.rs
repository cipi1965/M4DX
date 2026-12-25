// SPDX-License-Identifier: LGPL-3.0-or-later
//! Content identity of a converter dylib (MSC, libdxilconv) for the shader cache's keys
//! (`M4DX_CACHE_ID=content`, shader_cache.rs): the file's size, every slice's LC_UUID (the linker derives
//! it from the output's content) and, for libdxilconv, the patch stamp tools/dxilconv/build.sh leaves next
//! to it (`<dylib>.patch-sha256`). Copies have the same identity wherever they are and whatever their
//! mtime; reading it takes a few small reads. tools/shader-cache.py computes the same string.
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

/// `<size>:<cputype hex>-<uuid hex>[,...][:patch=<stamp>]`. A slice without LC_UUID gets a hash of the
/// whole file (`sip-<hex>`) in its place; None when the file can't be read or isn't a 64-bit Mach-O.
pub fn of(path: &Path) -> Option<String> {
    let f = File::open(path).ok()?;
    let size = f.metadata().ok()?.len();
    let mut slices = Vec::new();
    for at in slice_offsets(&f)? {
        let (cpu, uuid) = slice_uuid(&f, at)?;
        let id = match uuid {
            Some(u) => u.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            None => format!("sip-{:032x}", crate::pso_cache::library_id(&std::fs::read(path).ok()?, "")),
        };
        slices.push(format!("{cpu:x}-{id}"));
    }
    let mut stamp = path.as_os_str().to_owned();
    stamp.push(".patch-sha256");
    let stamp = std::fs::read_to_string(stamp).ok().and_then(|s| s.split_whitespace().next().map(|w| format!(":patch={w}")));
    Some(format!("{size}:{}{}", slices.join(","), stamp.unwrap_or_default()))
}

/// Where the file's Mach-O slices start (0 for a thin file).
fn slice_offsets(f: &File) -> Option<Vec<u64>> {
    let mut h = [0u8; 8];
    f.read_exact_at(&mut h, 0).ok()?;
    let be = |b: &[u8]| b.iter().fold(0u64, |v, &x| v << 8 | x as u64);
    // Fat headers are big-endian: fat_arch is 20 bytes (offset at 8, 32 bits), fat_arch_64 32 bytes.
    let (step, off_len) = match be(&h[..4]) {
        0xcafe_babe => (20u64, 4),
        0xcafe_babf => (32, 8),
        _ => return Some(vec![0]),
    };
    let n = be(&h[4..]);
    if n == 0 || n > 16 {
        return None;
    }
    let mut v = Vec::new();
    for i in 0..n {
        let mut a = [0u8; 16];
        f.read_exact_at(&mut a, 8 + i * step).ok()?;
        v.push(be(&a[8..8 + off_len]));
    }
    Some(v)
}

/// CPU type and LC_UUID of the 64-bit Mach-O at `at`.
fn slice_uuid(f: &File, at: u64) -> Option<(u32, Option<[u8; 16]>)> {
    let mut h = [0u8; 32];
    f.read_exact_at(&mut h, at).ok()?;
    let le = |b: &[u8]| u32::from_le_bytes(b.try_into().unwrap());
    if le(&h[..4]) != 0xfeed_facf {
        return None;
    }
    let (cpu, ncmds, len) = (le(&h[4..8]), le(&h[16..20]), le(&h[20..24]) as usize);
    if len > 1 << 20 {
        return None;
    }
    let mut c = vec![0u8; len];
    f.read_exact_at(&mut c, at + 32).ok()?;
    let mut i = 0;
    for _ in 0..ncmds {
        let cmd = le(c.get(i..i + 4)?);
        let n = le(c.get(i + 4..i + 8)?) as usize;
        if cmd == 0x1b {
            return Some((cpu, Some(c.get(i + 8..i + 24)?.try_into().ok()?)));
        }
        if n < 8 {
            return None;
        }
        i += n;
    }
    Some((cpu, None))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A minimal 64-bit Mach-O: header, an LC_SOURCE_VERSION and (with `uuid`) an LC_UUID, then `pad` bytes.
    pub fn thin(cpu: u32, uuid: Option<[u8; 16]>, pad: usize) -> Vec<u8> {
        let mut c: Vec<u8> = Vec::new();
        for x in [0x2au32, 16, 0, 0] {
            c.extend(x.to_le_bytes());
        }
        if let Some(u) = uuid {
            c.extend(0x1bu32.to_le_bytes());
            c.extend(24u32.to_le_bytes());
            c.extend(u);
        }
        let mut v = Vec::new();
        for x in [0xfeed_facfu32, cpu, 0, 6, if uuid.is_some() { 2 } else { 1 }, c.len() as u32, 0, 0] {
            v.extend(x.to_le_bytes());
        }
        v.extend(c);
        v.resize(v.len() + pad, 0);
        v
    }

    fn fat(slices: &[Vec<u8>]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend(0xcafe_babeu32.to_be_bytes());
        v.extend((slices.len() as u32).to_be_bytes());
        let mut off = 4096u32;
        for s in slices {
            for x in [7u32, 3, off, s.len() as u32, 12] {
                v.extend(x.to_be_bytes());
            }
            off += 4096;
        }
        for (i, s) in slices.iter().enumerate() {
            v.resize(4096 * (i + 1), 0);
            v.extend(s);
        }
        v
    }

    pub fn temp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("m4dx-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn copies_share_an_identity() {
        let d = temp("cache-id");
        let write = |sub: &str, b: &[u8]| {
            std::fs::create_dir_all(d.join(sub)).unwrap();
            let p = d.join(sub).join("lib.dylib");
            std::fs::write(&p, b).unwrap();
            p
        };
        let base = fat(&[thin(0x100_0007, Some([1; 16]), 64), thin(0x100_000c, Some([2; 16]), 64)]);
        let a = write("a", &base);
        let b = write("b", &base);
        File::options().write(true).open(&b).unwrap().set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000)).unwrap();
        let id = of(&a).unwrap();
        assert_eq!(id, format!("{}:1000007-{},100000c-{}", base.len(), "01".repeat(16), "02".repeat(16)));
        assert_eq!(Some(&id), of(&b).as_ref());
        assert_ne!(crate::shader_cache::path_identity(&a), crate::shader_cache::path_identity(&b));
        // Another build: one slice's UUID, or only the size, differs.
        assert_ne!(Some(&id), of(&write("c", &fat(&[thin(0x100_0007, Some([1; 16]), 64), thin(0x100_000c, Some([3; 16]), 64)]))).as_ref());
        let mut longer = base.clone();
        longer.push(0);
        assert_ne!(Some(&id), of(&write("d", &longer)).as_ref());
        // The patch stamp counts.
        std::fs::write(d.join("b/lib.dylib.patch-sha256"), "abc\n").unwrap();
        assert_eq!(of(&b).unwrap(), format!("{id}:patch=abc"));
        // Without LC_UUID the bytes decide.
        let (n1, n2) = (thin(0x100_000c, None, 64), thin(0x100_000c, None, 64));
        let mut n3 = n1.clone();
        *n3.last_mut().unwrap() = 1;
        let (n1, n2, n3) = (of(&write("e", &n1)), of(&write("f", &n2)), of(&write("g", &n3)));
        assert!(n1.as_ref().unwrap().contains("sip-"));
        assert_eq!(n1, n2);
        assert_ne!(n1, n3);
        assert_eq!(of(&write("h", b"not a dylib at all, just text, but long enough to read")), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The real converters, when this Mac has them: a copy has the original's identity.
    #[test]
    fn copy_of_the_installed_dxilconv() {
        let Some(p) = crate::dxilconv::path() else { return };
        let d = temp("cache-id-real");
        let c = d.join("libdxilconv.dylib");
        std::fs::copy(p, &c).unwrap();
        let mut stamp = p.as_os_str().to_owned();
        stamp.push(".patch-sha256");
        if Path::new(&stamp).exists() {
            std::fs::copy(&stamp, d.join("libdxilconv.dylib.patch-sha256")).unwrap();
        }
        assert_eq!(of(p), of(&c));
        assert!(of(p).is_some());
        let _ = std::fs::remove_dir_all(&d);
    }
}
