// SPDX-License-Identifier: LGPL-2.1-or-later
// Generates Rust bindings for the PE<->unix wire format from include/m4dx/unixcalls.h,
// so the two sides cannot drift apart.
use std::{env, path::PathBuf};

fn main() {
    let header = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("../../include/m4dx/unixcalls.h");
    println!("cargo:rerun-if-changed={}", header.display());
    let bindings = bindgen::Builder::default()
        .header(header.to_str().unwrap())
        .use_core()
        .prepend_enum_name(false)
        .default_enum_style(bindgen::EnumVariation::Consts)
        .layout_tests(true)
        .generate()
        .expect("bindgen failed on unixcalls.h");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("unixcalls.rs");
    bindings.write_to_file(out).expect("cannot write bindings");
}
