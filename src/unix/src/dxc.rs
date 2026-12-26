// SPDX-License-Identifier: LGPL-3.0-or-later
//! HLSL -> DXIL through Microsoft's dxcompiler (DirectXShaderCompiler, NCSA/MIT), built for macOS
//! from source by `tools/dxilconv/build.sh`. Loaded at runtime from `$M4DX_DXC_PATH` (file or
//! directory) or the development toolchain path. Used for shaders M4DX generates itself (the
//! stream-output pass-through GS, so.rs), and to disassemble and reassemble an application GS
//! that stream output instruments (sogs.rs). It never compiles application HLSL.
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
const CLSID_DXC_UTILS: Guid = Guid(0x6245d6af, 0x66e0, 0x48fd, [0x80, 0xb4, 0x4d, 0x27, 0x17, 0x96, 0x74, 0x8c]);
const IID_IDXC_UTILS: Guid = Guid(0x4605c4cb, 0x2019, 0x492a, [0xad, 0xa4, 0x65, 0xf2, 0x0b, 0xb7, 0xd6, 0x7f]);
const CLSID_DXC_ASSEMBLER: Guid = Guid(0xd728db68, 0xf903, 0x4f80, [0x94, 0xcd, 0xdc, 0xcf, 0x76, 0xec, 0x71, 0x51]);
const IID_IDXC_ASSEMBLER: Guid = Guid(0x091f7a26, 0x1c1f, 0x4948, [0x90, 0x4b, 0xe6, 0xe3, 0xa8, 0xa7, 0x71, 0xd5]);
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

/// The object (or error text) of an IDxcOperationResult; releases it.
unsafe fn take_result(result: *mut c_void, what: &str) -> Result<Vec<u8>, String> {
    unsafe {
        // IDxcOperationResult: GetStatus (3), GetResult (4), GetErrorBuffer (5).
        let mut status = 0i32;
        method::<unsafe extern "C" fn(*mut c_void, *mut i32) -> i32>(result, 3)(result, &mut status);
        let out = if status >= 0 {
            let mut blob: *mut c_void = std::ptr::null_mut();
            method::<unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> i32>(result, 4)(result, &mut blob);
            let bytes = if blob.is_null() { Vec::new() } else { blob_bytes(blob) };
            release(blob);
            if bytes.is_empty() { Err(format!("{what} produced no output")) } else { Ok(bytes) }
        } else {
            let mut blob: *mut c_void = std::ptr::null_mut();
            method::<unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> i32>(result, 5)(result, &mut blob);
            let msg = if blob.is_null() { Vec::new() } else { blob_bytes(blob) };
            release(blob);
            Err(format!("{what}: {}", String::from_utf8_lossy(&msg)))
        };
        release(result);
        out
    }
}

/// LLVM assembly text of a DXIL container (IDxcCompiler3::Disassemble).
pub fn disassemble(container: &[u8]) -> Result<String, String> {
    let d = get()?;
    unsafe {
        let mut compiler: *mut c_void = std::ptr::null_mut();
        let hr = (d.create)(&CLSID_DXC_COMPILER, &IID_IDXC_COMPILER3, &mut compiler);
        if hr < 0 || compiler.is_null() {
            return Err(format!("DxcCreateInstance: {hr:#x}"));
        }
        let buf = DxcBuffer { ptr: container.as_ptr() as *const c_void, size: container.len(), encoding: 0 };
        let mut result: *mut c_void = std::ptr::null_mut();
        type DisasmFn = unsafe extern "C" fn(*mut c_void, *const DxcBuffer, *const Guid, *mut *mut c_void) -> i32;
        let hr = method::<DisasmFn>(compiler, 4)(compiler, &buf, &IID_IDXC_OPERATION_RESULT, &mut result);
        release(compiler);
        if hr < 0 || result.is_null() {
            return Err(format!("Disassemble: {hr:#x}"));
        }
        let mut text = take_result(result, "disassemble")?;
        while text.last() == Some(&0) {
            text.pop();
        }
        String::from_utf8(text).map_err(|e| format!("disassembly: {e}"))
    }
}

/// A DXIL container from LLVM assembly text (IDxcAssembler::AssembleToContainer; not validated).
pub fn assemble(text: &str) -> Result<Vec<u8>, String> {
    let d = get()?;
    unsafe {
        let mut utils: *mut c_void = std::ptr::null_mut();
        let hr = (d.create)(&CLSID_DXC_UTILS, &IID_IDXC_UTILS, &mut utils);
        if hr < 0 || utils.is_null() {
            return Err(format!("DxcCreateInstance(utils): {hr:#x}"));
        }
        // IDxcUtils::CreateBlob (6) copies the bytes.
        let mut blob: *mut c_void = std::ptr::null_mut();
        type CreateBlobFn = unsafe extern "C" fn(*mut c_void, *const c_void, u32, u32, *mut *mut c_void) -> i32;
        let hr = method::<CreateBlobFn>(utils, 6)(utils, text.as_ptr() as *const c_void, text.len() as u32, 65001, &mut blob);
        release(utils);
        if hr < 0 || blob.is_null() {
            return Err(format!("CreateBlob: {hr:#x}"));
        }
        let mut asm: *mut c_void = std::ptr::null_mut();
        let hr = (d.create)(&CLSID_DXC_ASSEMBLER, &IID_IDXC_ASSEMBLER, &mut asm);
        if hr < 0 || asm.is_null() {
            release(blob);
            return Err(format!("DxcCreateInstance(assembler): {hr:#x}"));
        }
        let mut result: *mut c_void = std::ptr::null_mut();
        type AssembleFn = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> i32;
        let hr = method::<AssembleFn>(asm, 3)(asm, blob, &mut result);
        release(asm);
        release(blob);
        if hr < 0 || result.is_null() {
            return Err(format!("AssembleToContainer: {hr:#x}"));
        }
        take_result(result, "assemble")
    }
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
