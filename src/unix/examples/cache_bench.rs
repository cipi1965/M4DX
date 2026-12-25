// SPDX-License-Identifier: LGPL-3.0-or-later
//! Shader conversion with and without the cache, on dumped application shaders (M4DX_SHADER_DUMP: <hash>.bin).
//! Usage: M4DX_SHADER_CACHE=<empty dir> cache_bench <dir> [every nth file] [threads]
//! Prints the thread CPU time per shader of a full conversion (DXBC -> DXIL, rewrites, MSC, storing the
//! entry) and of a cache hit (key and load), and a digest of the DXIL and of the metallibs to compare
//! two builds of the converters. No root signature: MSC lays the bindings out itself. CPU only, no Metal device.
use m4dxbridge::{dxilconv, msc, pso_cache, shader_cache, stats};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

#[derive(Default, Clone, Copy)]
struct Sum {
    n: u64,
    failed: u64,
    dxbc: u64,
    rewrite: u64,
    msc: u64,
    store: u64,
    hit: u64,
    hits: u64,
    dxil: u128,
    metallib: u128,
}

fn cpu<R>(ns: &mut u64, f: impl FnOnce() -> R) -> R {
    let a = stats::thread_cpu_ns();
    let r = f();
    *ns += stats::thread_cpu_ns() - a;
    r
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dir = args.get(1).expect("usage: cache_bench <dir> [every nth file] [threads]");
    let num = |i: usize| args.get(i).and_then(|v| v.parse::<usize>().ok()).unwrap_or(1);
    let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "bin")).collect();
    files.sort();
    let files: Vec<_> = files.into_iter().step_by(num(2)).collect();
    let conv = msc::get().expect("MSC");
    use dxilconv::rw;
    let flags = dxilconv::rewrite_flags() & !(rw::CULL_TO_CLIP | rw::RT_SAMPLES);
    let opts = || msc::Options { no_cache: true, ..Default::default() };
    let total = Mutex::new(Sum::default());
    let pass = |f: &(dyn Fn(&[u8], &mut Sum) + Sync)| {
        let next = AtomicUsize::new(0);
        let t0 = std::time::Instant::now();
        std::thread::scope(|s| {
            for _ in 0..num(3) {
                s.spawn(|| {
                    let mut sum = Sum::default();
                    while let Some(p) = files.get(next.fetch_add(1, Relaxed)) {
                        f(&std::fs::read(p).unwrap(), &mut sum);
                    }
                    let mut t = total.lock().unwrap();
                    t.n += sum.n;
                    t.failed += sum.failed;
                    t.dxbc += sum.dxbc;
                    t.rewrite += sum.rewrite;
                    t.msc += sum.msc;
                    t.store += sum.store;
                    t.hit += sum.hit;
                    t.hits += sum.hits;
                    t.dxil ^= sum.dxil;
                    t.metallib ^= sum.metallib;
                });
            }
        });
        t0.elapsed().as_secs_f64()
    };
    let cold = pass(&|code, s| {
        s.n += 1;
        let r: Option<()> = (|| {
            let dxil = if dxilconv::is_dxbc_bytecode(code) { cpu(&mut s.dxbc, || dxilconv::convert(code)).ok()? } else { code.to_vec() };
            let dxil = cpu(&mut s.rewrite, || dxilconv::rewrite(&dxil, flags, &[])).ok()?.map_or(dxil, |r| r.0);
            s.dxil ^= pso_cache::library_id(&dxil, "");
            let c = cpu(&mut s.msc, || conv.convert_with(&dxil, None, &opts())).ok()?;
            s.metallib ^= pso_cache::library_id(&c.metallib, &c.entry_point);
            let k = shader_cache::key_pre(code, 0, flags, &[], &opts())?;
            cpu(&mut s.store, || shader_cache::store(&k, &c));
            Some(())
        })();
        s.failed += r.is_none() as u64;
    });
    let warm = pass(&|code, s| s.hits += cpu(&mut s.hit, || shader_cache::key_pre(code, 0, flags, &[], &opts()).and_then(|k| shader_cache::load(&k))).is_some() as u64);
    let t = *total.lock().unwrap();
    let ms = |ns: u64| ns as f64 / 1e6 / t.n as f64;
    println!("{} {}: {} shaders ({} failed), {} threads", std::env::consts::ARCH, if std::env::var("M4DX_CACHE_ID").is_ok_and(|v| v == "content") { "content keys" } else { "path keys" }, t.n, t.failed, num(3));
    println!("full conversion: {:.3} ms CPU per shader (dxbc {:.3}, rewrites {:.3}, msc {:.3}, store {:.3}), wall {cold:.1} s", ms(t.dxbc + t.rewrite + t.msc + t.store), ms(t.dxbc), ms(t.rewrite), ms(t.msc), ms(t.store));
    println!("cache hit: {:.3} ms CPU per shader, {} hits, wall {warm:.2} s", ms(t.hit), t.hits);
    println!("digests: dxil {:032x} metallib {:032x}", t.dxil, t.metallib);
}
