// SPDX-License-Identifier: LGPL-2.1-or-later
//! DXBC -> DXIL through Microsoft's dxilconv (DirectXShaderCompiler, NCSA), built for macOS by
//! `tools/dxilconv/build.sh` (never the copy bundled in D3DMetal/GPTK). Loaded at runtime from
//! `$M4DX_DXILCONV_PATH` (file or directory) or the development toolchain path.
//!
//! Shader model 5.x bytecode (FXC, D3DCompile) has `SHDR`/`SHEX` parts and no `DXIL` part.
use std::ffi::{CStr, c_char, c_void};
use std::path::PathBuf;
use std::sync::OnceLock;

type ConvertFn = unsafe extern "C" fn(*const c_void, u32, *mut *mut c_void, *mut u32, *mut *mut c_char) -> i32;
type FreeFn = unsafe extern "C" fn(*mut c_void);

struct DxilConv {
    _lib: libloading::Library,
    convert: ConvertFn,
    free: FreeFn,
}
unsafe impl Send for DxilConv {}
unsafe impl Sync for DxilConv {}

static CONV: OnceLock<Result<DxilConv, String>> = OnceLock::new();

fn candidates() -> Vec<PathBuf> {
    let name = "libdxilconv.dylib";
    let mut v = Vec::new();
    if let Ok(p) = std::env::var("M4DX_DXILCONV_PATH") {
        let p = PathBuf::from(p);
        v.push(if p.is_dir() { p.join(name) } else { p });
    }
    if let Ok(home) = std::env::var("HOME") {
        let arch = if cfg!(target_arch = "x86_64") { "x86_64" } else { "arm64" };
        v.push(PathBuf::from(home).join(format!("Developer/toolchains/dxilconv-{arch}/{name}")));
    }
    v
}

fn get() -> Result<&'static DxilConv, &'static str> {
    CONV.get_or_init(|| {
        let mut last = String::from("not found");
        for path in candidates() {
            if !path.exists() {
                continue;
            }
            match unsafe { libloading::Library::new(&path) } {
                Ok(lib) => unsafe {
                    let convert = *lib.get::<ConvertFn>(b"m4dx_dxbc_to_dxil\0").map_err(|e| e.to_string())?;
                    let free = *lib.get::<FreeFn>(b"m4dx_dxilconv_free\0").map_err(|e| e.to_string())?;
                    return Ok(DxilConv { _lib: lib, convert, free });
                },
                Err(e) => last = format!("{}: {e}", path.display()),
            }
        }
        Err(format!("dxilconv not available ({last}); build it with tools/dxilconv/build.sh or set M4DX_DXILCONV_PATH"))
    })
    .as_ref()
    .map_err(|e| e.as_str())
}

/// Finds a part in a DXBC container.
pub fn find_part<'a>(container: &'a [u8], fourcc: &[u8; 4]) -> Option<&'a [u8]> {
    if container.len() < 32 || &container[0..4] != b"DXBC" {
        return None;
    }
    let count = u32::from_le_bytes(container[28..32].try_into().ok()?) as usize;
    for i in 0..count {
        let at = 32 + i * 4;
        let off = u32::from_le_bytes(container.get(at..at + 4)?.try_into().ok()?) as usize;
        let hdr = container.get(off..off + 8)?;
        let size = u32::from_le_bytes(hdr[4..8].try_into().ok()?) as usize;
        if &hdr[0..4] == fourcc {
            return container.get(off + 8..off + 8 + size);
        }
    }
    None
}

/// True for SM 4/5 bytecode that MSC can't take directly.
pub fn is_dxbc_bytecode(container: &[u8]) -> bool {
    find_part(container, b"DXIL").is_none() && (find_part(container, b"SHEX").is_some() || find_part(container, b"SHDR").is_some())
}

/// Converts a DXBC (SM 4/5) container into a DXIL container.
pub fn convert(dxbc: &[u8]) -> Result<Vec<u8>, String> {
    let c = get()?;
    let (mut out, mut out_size, mut diag) = (std::ptr::null_mut(), 0u32, std::ptr::null_mut());
    let hr = unsafe { (c.convert)(dxbc.as_ptr() as *const c_void, dxbc.len() as u32, &mut out, &mut out_size, &mut diag) };
    let msg = if diag.is_null() {
        String::new()
    } else {
        let m = unsafe { CStr::from_ptr(diag) }.to_string_lossy().into_owned();
        unsafe { (c.free)(diag as *mut c_void) };
        m
    };
    if hr < 0 || out.is_null() {
        return Err(format!("dxilconv failed (hr 0x{:08x}): {msg}", hr as u32));
    }
    let v = unsafe { std::slice::from_raw_parts(out as *const u8, out_size as usize) }.to_vec();
    unsafe { (c.free)(out) };
    Ok(v)
}
