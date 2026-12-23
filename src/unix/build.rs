// SPDX-License-Identifier: LGPL-3.0-or-later
// 1. Rust bindings for the PE<->unix wire format (include/m4dx/unixcalls.h), so the two sides
//    cannot drift apart.
// 2. Runtime-loaded bindings for Apple's Metal Shader Converter C API, generated from the headers
//    of the user's MSC install (Apple's headers are not redistributed with M4DX). Set MSC_ROOT to
//    the install prefix (default ~/Developer/toolchains/msc-4.0b3, then /usr/local).
// 3. MSC's tessellator lookup tables, from the same install (see the end of main).
// 4. The build id (M4DX_BUILD_ID), see tools/build-id.sh.
use std::{env, path::PathBuf};

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());

    let sdk = std::process::Command::new("xcrun").args(["--sdk", "macosx", "--show-sdk-path"]).output().expect("xcrun");
    let sdk = String::from_utf8(sdk.stdout).unwrap().trim().to_string();

    let header = manifest.join("../../include/m4dx/unixcalls.h");
    println!("cargo:rerun-if-changed={}", header.display());
    bindgen::Builder::default()
        .header(header.to_str().unwrap())
        .clang_args(["-isysroot", &sdk])
        .derive_default(true)
        .use_core()
        .prepend_enum_name(false)
        .default_enum_style(bindgen::EnumVariation::Consts)
        .layout_tests(true)
        .generate()
        .expect("bindgen failed on unixcalls.h")
        .write_to_file(out.join("unixcalls.rs"))
        .expect("cannot write bindings");

    // 4. The build id (tools/build-id.sh), checked against the PE side's in the probe. tools/build.sh
    //    exports M4DX_BUILD_ID so both halves of one build agree; a bare `cargo build` runs the script.
    println!("cargo:rerun-if-env-changed=M4DX_BUILD_ID");
    // upscale.rs: Metal's temporal scaler (DLSS from M4DX's nvngx.dll), called through the Objective-C runtime.
    println!("cargo:rustc-link-lib=framework=MetalFX");
    let build_id = env::var("M4DX_BUILD_ID").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| {
        std::process::Command::new(manifest.join("../../tools/build-id.sh"))
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".into())
    });
    println!("cargo:rustc-env=M4DX_BUILD_ID={build_id}");

    println!("cargo:rerun-if-env-changed=MSC_ROOT");
    let home = env::var("HOME").unwrap_or_default();
    let candidates = [
        env::var("MSC_ROOT").ok().map(PathBuf::from),
        Some(PathBuf::from(&home).join("Developer/toolchains/msc-4.0b3")),
        Some(PathBuf::from("/usr/local")),
    ];
    let root = candidates
        .into_iter()
        .flatten()
        .find(|r| r.join("include/metal_irconverter/metal_irconverter.h").exists())
        .expect("Metal Shader Converter headers not found: install MSC 4.0 or set MSC_ROOT");
    let msc_header = root.join("include/metal_irconverter/metal_irconverter.h");
    println!("cargo:rerun-if-changed={}", msc_header.display());
    bindgen::Builder::default()
        .header(msc_header.to_str().unwrap())
        .clang_args(["-isysroot", &sdk, "-I", root.join("include").to_str().unwrap()])
        .allowlist_function("IR.*")
        .allowlist_type("IR.*")
        .allowlist_var("IR.*|kIR.*")
        .dynamic_library_name("MscLib")
        .dynamic_link_require_all(false)
        .wrap_unsafe_ops(true)
        .prepend_enum_name(false)
        .default_enum_style(bindgen::EnumVariation::Consts)
        .layout_tests(false)
        .generate()
        .expect("bindgen failed on metal_irconverter.h")
        .write_to_file(out.join("msc.rs"))
        .expect("cannot write MSC bindings");

    // 3. The tessellator lookup tables that MSC's tessellation emulation reads at
    //    kIRRuntimeTessellatorTablesBindPoint, extracted from the install's runtime header into
    //    one blob (counts-and-offsets as little-endian u32, then the lookup bytes).
    let tables = root.join("include/metal_irconverter_runtime/ir_tessellator_tables.h");
    println!("cargo:rerun-if-changed={}", tables.display());
    let src = std::fs::read_to_string(&tables).expect("ir_tessellator_tables.h not found in the MSC install");
    let numbers = |name: &str| -> Vec<u64> {
        // The definition: the occurrence followed by `=` before any `;` (not the extern declaration).
        let body = src
            .match_indices(name)
            .map(|(i, _)| &src[i + name.len()..])
            .find(|r| r.find('=').is_some_and(|e| !r[..e].contains(';')))
            .unwrap_or_else(|| panic!("{name} not defined in ir_tessellator_tables.h"));
        let body = &body[body.find('=').unwrap() + 1..];
        let body = &body[..body.find(';').unwrap()];
        body.lines()
            .map(|l| l.split("//").next().unwrap())
            .flat_map(|l| l.split(|c: char| !c.is_ascii_digit()))
            .filter(|t| !t.is_empty())
            .map(|t| t.parse().unwrap())
            .collect()
    };
    let counts = numbers("kIRTessellatorTablesCountsAndOffset[");
    let lookup = numbers("kIRTessellatorTablesLookupTable[");
    assert_eq!(counts.len(), 64 * 64 * 2, "unexpected tessellator counts table");
    let declared = numbers("kIRRuntimeTessellatorTablesLookupTableLength");
    assert_eq!(declared.first().copied(), Some(lookup.len() as u64), "unexpected tessellator lookup table");
    let mut blob: Vec<u8> = counts.iter().flat_map(|&v| (v as u32).to_le_bytes()).collect();
    blob.extend(lookup.iter().map(|&v| u8::try_from(v).expect("tessellator lookup value")));
    std::fs::write(out.join("tessellator_tables.bin"), blob).expect("cannot write tessellator tables");
}
