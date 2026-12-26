// SPDX-License-Identifier: LGPL-3.0-or-later
//! Prints the LLVM assembly of a shader (DXBC goes through dxilconv first).
//! Usage: cargo run --example dxil_disasm -- <file> [--roundtrip]
fn main() {
    let path = std::env::args().nth(1).expect("usage: dxil_disasm <file>");
    let data = std::fs::read(&path).unwrap();
    let data = if path.ends_with(".hlsl") { m4dxbridge::dxc::compile(&String::from_utf8(data).unwrap(), "gs_6_0").unwrap() } else { data };
    let dxil = if m4dxbridge::dxilconv::is_dxbc_bytecode(&data) { m4dxbridge::dxilconv::convert(&data).unwrap() } else { data };
    let text = m4dxbridge::dxc::disassemble(&dxil).unwrap();
    println!("{text}");
    // --so NAME:COUNT : instrument the GS for SO of NAME0 (COUNT components, slot 0, stride 4*COUNT).
    if let Some(i) = std::env::args().position(|a| a == "--so") {
        let spec = std::env::args().nth(i + 1).unwrap();
        let (name, count) = spec.split_once(':').unwrap();
        let mut e: m4dxbridge::wire::m4dx_so_entry = unsafe { std::mem::zeroed() };
        for (i, b) in name.bytes().enumerate() {
            e.semantic[i] = b as _;
        }
        e.component_count = count.parse().unwrap();
        let (t, r) = m4dxbridge::sogs::instrument_text(&text, &[e], &[4 * e.component_count, 0, 0, 0]).unwrap();
        println!("{t}");
        eprintln!("{r:?}");
        let c = m4dxbridge::dxc::assemble(&t).unwrap();
        match m4dxbridge::msc::get().unwrap().convert_with(&c, None, &Default::default()) {
            Ok(_) => eprintln!("MSC ok"),
            Err(e) => eprintln!("MSC: {e}"),
        }
    }
    if std::env::args().any(|a| a == "--iid") {
        let t = m4dxbridge::sogs::offset_instance_id_text(&text).unwrap().expect("no SV_InstanceID");
        println!("{t}");
        let c = m4dxbridge::dxc::assemble(&t).unwrap();
        match m4dxbridge::msc::get().unwrap().convert_with(&c, None, &Default::default()) {
            Ok(_) => eprintln!("MSC ok"),
            Err(e) => eprintln!("MSC: {e}"),
        }
    }
    if std::env::args().any(|a| a == "--roundtrip") {
        let c = m4dxbridge::dxc::assemble(&text).unwrap();
        eprintln!("reassembled: {} bytes", c.len());
        match m4dxbridge::msc::get().unwrap().convert_with(&c, None, &Default::default()) {
            Ok(_) => eprintln!("MSC ok"),
            Err(e) => eprintln!("MSC: {e}"),
        }
    }
}
