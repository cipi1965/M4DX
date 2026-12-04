// SPDX-License-Identifier: LGPL-3.0-or-later
// 1. Rust bindings for the PE<->unix wire format (include/m4dx/unixcalls.h), so the two sides
//    cannot drift apart.
// 2. Runtime-loaded bindings for Apple's Metal Shader Converter C API, generated from the headers
//    of the user's MSC install (Apple's headers are not redistributed with M4DX). Set MSC_ROOT to
//    the install prefix (default ~/Developer/toolchains/msc-4.0b3, then /usr/local).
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
}
