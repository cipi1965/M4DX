// SPDX-License-Identifier: LGPL-3.0-or-later
//! HLSL -> DXIL through Microsoft's dxcompiler (DirectXShaderCompiler, NCSA/MIT), built for macOS
//! from source by `tools/dxilconv/build.sh`. Loaded at runtime from `$M4DX_DXC_PATH` (file or
//! directory) or the development toolchain path. Used for shaders M4DX generates itself (the
//! stream-output pass-through GS, so.rs); never for application shaders.
//!
//! Raw COM: on non-Windows DXC's interfaces have the plain IUnknown vtable (QueryInterface,
//! AddRef, Release) followed by the interface methods, and wide strings are 32-bit wchar_t.
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::OnceLock;

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid(u32, u16, u16, [u8; 8]);

const CLSID_DXC_COMPILER: Guid = Guid(0x73e22d93, 0xe6ce, 0x47f3, [0xb5, 0xbf, 0xf0, 0x66, 0x4f, 0x39, 0xc1, 0xb0]);
const IID_IDXC_COMPILER3: Guid = Guid(0x228b4687, 0x5a6a, 0x4730, [0x90, 0x0c, 0x97, 0x02, 0xb2, 0x20, 0x3f, 0x54]);
const IID_IDXC_OPERATION_RESULT: Guid = Guid(0xcedb484a, 0xd4e9, 0x445a, [0xb9, 0x91, 0xca, 0x21, 0xca, 0x15, 0x7d, 0xc2]);

type CreateInstance = unsafe extern "C" fn(*const Guid, *const Guid, *mut *mut c_void) -> i32;

#[repr(C)]
struct DxcBuffer {
    ptr: *const c_void,
    size: usize,
    encoding: u32,
}

struct Dxc {
    _lib: libloading::Library,
    create: CreateInstance,
}
unsafe impl Send for Dxc {}
unsafe impl Sync for Dxc {}

static DXC: OnceLock<Result<Dxc, String>> = OnceLock::new();

fn candidates() -> Vec<PathBuf> {
    let name = "libdxcompiler.dylib";
    let mut v = Vec::new();
    if let Ok(p) = std::env::var("M4DX_DXC_PATH") {
        let p = PathBuf::from(p);
        v.push(if p.is_dir() { p.join(name) } else { p });
    }
    if let Ok(home) = std::env::var("HOME") {
        let arch = if cfg!(target_arch = "x86_64") { "x86_64" } else { "arm64" };
        v.push(PathBuf::from(home).join(format!("Developer/toolchains/dxcompiler-{arch}/{name}")));
    }
    v
}

fn get() -> Result<&'static Dxc, &'static str> {
    DXC.get_or_init(|| {
        let mut last = String::from("not found");
        for path in candidates() {
            if !path.exists() {
                continue;
            }
            match unsafe { libloading::Library::new(&path) } {
                Ok(lib) => match unsafe { lib.get::<CreateInstance>(b"DxcCreateInstance\0") } {
                    Ok(f) => {
                        let create = *f;
                        return Ok(Dxc { _lib: lib, create });
                    }
                    Err(e) => last = format!("{}: {e}", path.display()),
                },
                Err(e) => last = format!("{}: {e}", path.display()),
            }
        }
        Err(format!("dxcompiler not available ({last}); build it with tools/dxilconv/build.sh or set M4DX_DXC_PATH"))
    })
    .as_ref()
    .map_err(|e| e.as_str())
}

/// The vtable entry `i` of a COM object.
unsafe fn method<T: Copy>(obj: *mut c_void, i: usize) -> T {
    unsafe {
        let vtbl = *(obj as *const *const usize);
        std::mem::transmute_copy(&*vtbl.add(i))
    }
}

unsafe fn release(obj: *mut c_void) {
    if !obj.is_null() {
        unsafe { method::<unsafe extern "C" fn(*mut c_void) -> u32>(obj, 2)(obj) };
    }
}

/// IDxcBlob contents.
unsafe fn blob_bytes(blob: *mut c_void) -> Vec<u8> {
    unsafe {
        let ptr = method::<unsafe extern "C" fn(*mut c_void) -> *const u8>(blob, 3)(blob);
        let n = method::<unsafe extern "C" fn(*mut c_void) -> usize>(blob, 4)(blob);
        if ptr.is_null() { Vec::new() } else { std::slice::from_raw_parts(ptr, n).to_vec() }
    }
}

fn wide(s: &str) -> Vec<u32> {
    s.chars().map(|c| c as u32).chain(std::iter::once(0)).collect()
}

/// Compiles HLSL `source` (entry point `main`) for `profile` (e.g. "gs_6_0") to a DXIL container.
pub fn compile(source: &str, profile: &str) -> Result<Vec<u8>, String> {
    let d = get()?;
    unsafe {
        let mut compiler: *mut c_void = std::ptr::null_mut();
        let hr = (d.create)(&CLSID_DXC_COMPILER, &IID_IDXC_COMPILER3, &mut compiler);
        if hr < 0 || compiler.is_null() {
            return Err(format!("DxcCreateInstance: {hr:#x}"));
        }
        let args: Vec<Vec<u32>> = ["-T", profile, "-E", "main", "-HV", "2021"].iter().map(|a| wide(a)).collect();
        let argv: Vec<*const u32> = args.iter().map(|a| a.as_ptr()).collect();
        let buf = DxcBuffer { ptr: source.as_ptr() as *const c_void, size: source.len(), encoding: 65001 /* UTF-8 */ };
        let mut result: *mut c_void = std::ptr::null_mut();
        type CompileFn = unsafe extern "C" fn(*mut c_void, *const DxcBuffer, *const *const u32, u32, *mut c_void, *const Guid, *mut *mut c_void) -> i32;
        let hr = method::<CompileFn>(compiler, 3)(compiler, &buf, argv.as_ptr(), argv.len() as u32, std::ptr::null_mut(), &IID_IDXC_OPERATION_RESULT, &mut result);
        release(compiler);
        if hr < 0 || result.is_null() {
            return Err(format!("Compile: {hr:#x}"));
        }
        // IDxcOperationResult: GetStatus (3), GetResult (4), GetErrorBuffer (5).
        let mut status = 0i32;
        method::<unsafe extern "C" fn(*mut c_void, *mut i32) -> i32>(result, 3)(result, &mut status);
        let out = if status >= 0 {
            let mut blob: *mut c_void = std::ptr::null_mut();
            method::<unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> i32>(result, 4)(result, &mut blob);
            let bytes = if blob.is_null() { Vec::new() } else { blob_bytes(blob) };
            release(blob);
            if bytes.is_empty() { Err("dxc produced no object".to_string()) } else { Ok(bytes) }
        } else {
            let mut blob: *mut c_void = std::ptr::null_mut();
            method::<unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> i32>(result, 5)(result, &mut blob);
            let msg = if blob.is_null() { Vec::new() } else { blob_bytes(blob) };
            release(blob);
            Err(format!("dxc: {}", String::from_utf8_lossy(&msg)))
        };
        release(result);
        out
    }
}
