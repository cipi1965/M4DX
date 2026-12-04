// SPDX-License-Identifier: LGPL-3.0-or-later
//! Converts every .dxbc file under a directory with dxilconv, then runs the DXIL through Metal
//! Shader Converter, and prints a summary. Usage: cargo run --example dxbc_batch -- <dir>
use std::path::Path;

fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, out);
        } else if p.extension().is_some_and(|x| x == "dxbc") {
            out.push(p);
        }
    }
}

fn main() {
    let dir = std::env::args().nth(1).expect("usage: dxbc_batch <dir>");
    let mut files = Vec::new();
    walk(Path::new(&dir), &mut files);
    files.sort();
    let msc = m4dxbridge::msc::get().expect("MSC");
    let (mut n, mut not_dxbc, mut conv_ok, mut msc_ok) = (0, 0, 0, 0);
    for f in &files {
        let data = std::fs::read(f).unwrap();
        n += 1;
        // SKIP=a.dxbc,b.dxbc: files known to crash MSC (it segfaults instead of returning an error).
        let base = f.file_name().unwrap().to_string_lossy().into_owned();
        if std::env::var("SKIP").is_ok_and(|s| s.split(',').any(|x| x == base)) {
            println!("SKIPPED   {base}");
            continue;
        }
        if !m4dxbridge::dxilconv::is_dxbc_bytecode(&data) {
            not_dxbc += 1;
            continue;
        }
        let name = f.strip_prefix(&dir).unwrap_or(f).display().to_string();
        if std::env::var_os("VERBOSE").is_some() {
            eprintln!("-> {name}");
        }
        match m4dxbridge::dxilconv::convert(&data) {
            Ok(dxil) => {
                conv_ok += 1;
                if std::env::var_os("CONV_ONLY").is_some() {
                    continue;
                }
                match msc.convert(&dxil, None, 0, false) {
                    Ok(_) => msc_ok += 1,
                    Err(e) => println!("MSC FAIL  {name}: {}", e.lines().next().unwrap_or("")),
                }
            }
            Err(e) => println!("CONV FAIL {name}: {}", e.lines().next().unwrap_or("")),
        }
    }
    println!("{n} files, {not_dxbc} not SM4/5 bytecode; dxilconv ok {conv_ok}, then MSC ok {msc_ok}");
}
