// SPDX-License-Identifier: LGPL-2.1-or-later
//! Native test (no Wine): DXIL from tests/triangle converts with MSC and loads as an MTLLibrary.
use objc2_metal::*;

fn dxil(name: &str) -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/triangle").join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e} (run tools/compile-hlsl.sh first)", p.display()))
}

#[test]
fn triangle_shaders_convert_and_load() {
    let msc = m4dxbridge::msc::get().expect("MSC");
    let dev = MTLCreateSystemDefaultDevice().expect("Metal device");
    for (file, want_stage) in [("triangle_vs.dxil", m4dxbridge::msc::IRShaderStageVertex), ("triangle_ps.dxil", m4dxbridge::msc::IRShaderStageFragment)] {
        let c = msc.convert(&dxil(file), None, 0, false).unwrap_or_else(|e| panic!("{file}: {e}"));
        assert_eq!(c.stage, want_stage, "{file}");
        assert!(!c.metallib.is_empty(), "{file}: empty metallib");
        assert!(c.reflection_json.contains("EntryPoint"), "{file}: no reflection");
        let data = dispatch2::DispatchData::from_bytes(&c.metallib);
        let lib = dev.newLibraryWithData_error(&data).unwrap_or_else(|e| panic!("{file}: newLibraryWithData: {e:?}"));
        let names = lib.functionNames();
        assert!(names.count() >= 1, "{file}: no functions");
        println!("{file}: {} bytes metallib, entry {}, functions {:?}", c.metallib.len(), c.entry_point, names);
    }
}
