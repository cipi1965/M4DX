// SPDX-License-Identifier: LGPL-2.1-or-later
//! Apple Metal Shader Converter (DXIL -> Metal IR), loaded at runtime.
//!
//! The dylib is found via `$M4DX_MSC_PATH` (file or directory), then the development toolchain
//! path, then MSC's default install location. A missing MSC is a clear error, not a load failure.
#![allow(non_upper_case_globals, non_camel_case_types, non_snake_case, dead_code, clippy::all)]

use std::ffi::{CStr, c_char};
use std::path::PathBuf;
use std::sync::OnceLock;

mod ffi {
    include!(concat!(env!("OUT_DIR"), "/msc.rs"));
}
pub use ffi::*;

pub struct Msc {
    lib: MscLib,
    pub path: PathBuf,
}
// The MSC C API is documented as usable from multiple threads with separate compiler objects.
unsafe impl Send for Msc {}
unsafe impl Sync for Msc {}

static MSC: OnceLock<Result<Msc, String>> = OnceLock::new();

fn candidates() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(p) = std::env::var("M4DX_MSC_PATH") {
        let p = PathBuf::from(p);
        v.push(if p.is_dir() { p.join("libmetalirconverter.dylib") } else { p });
    }
    if let Ok(home) = std::env::var("HOME") {
        v.push(PathBuf::from(home).join("Developer/toolchains/msc-4.0b3/lib/libmetalirconverter.dylib"));
    }
    v.push(PathBuf::from("/usr/local/lib/libmetalirconverter.dylib"));
    v
}

pub fn get() -> Result<&'static Msc, &'static str> {
    MSC.get_or_init(|| {
        let mut last = String::from("not found");
        for path in candidates() {
            if !path.exists() {
                continue;
            }
            match unsafe { MscLib::new(&path) } {
                Ok(lib) => return Ok(Msc { lib, path }),
                Err(e) => last = format!("{}: {e}", path.display()),
            }
        }
        Err(format!("Metal Shader Converter not available ({last}); install MSC 4.0 or set M4DX_MSC_PATH"))
    })
    .as_ref()
    .map_err(|e| e.as_str())
}

/// One converted shader.
pub struct Converted {
    pub metallib: Vec<u8>,
    pub stage: IRShaderStage,
    pub entry_point: String,
    pub reflection_json: String,
    /// Compute shaders: threads per threadgroup ([numthreads]).
    pub tg_size: [u32; 3],
}

/// Owns an IRRootSignature built from a descriptor.
pub struct RootSignature(pub *mut IRRootSignature);
unsafe impl Send for RootSignature {}
unsafe impl Sync for RootSignature {}
impl Drop for RootSignature {
    fn drop(&mut self) {
        if let Ok(m) = get() {
            unsafe { m.lib.IRRootSignatureDestroy(self.0) };
        }
    }
}

impl Msc {
    pub fn lib(&self) -> &MscLib {
        &self.lib
    }

    fn error_string(&self, err: *mut IRError) -> String {
        if err.is_null() {
            return "unknown MSC error".into();
        }
        unsafe {
            let code = self.lib.IRErrorGetCode(err);
            let payload = self.lib.IRErrorGetPayload(err) as *const c_char;
            let msg = if payload.is_null() { String::new() } else { CStr::from_ptr(payload).to_string_lossy().into_owned() };
            self.lib.IRErrorDestroy(err);
            format!("MSC error {code}: {msg}")
        }
    }

    pub fn root_signature(&self, desc: &IRVersionedRootSignatureDescriptor) -> Result<RootSignature, String> {
        let mut err: *mut IRError = std::ptr::null_mut();
        let rs = unsafe { self.lib.IRRootSignatureCreateFromDescriptor(desc, &mut err) };
        if rs.is_null() { Err(self.error_string(err)) } else { Ok(RootSignature(rs)) }
    }

    /// Converts one DXIL shader. `root_sig` = None uses the root signature embedded in the DXIL, if any.
    pub fn convert(&self, dxil: &[u8], root_sig: Option<&RootSignature>, int_rt_mask: u8, dual_source: bool) -> Result<Converted, String> {
        let l = &self.lib;
        unsafe {
            let compiler = l.IRCompilerCreate();
            if compiler.is_null() {
                return Err("IRCompilerCreate failed".into());
            }
            if let Some(rs) = root_sig {
                l.IRCompilerSetGlobalRootSignature(compiler, rs.0);
            }
            // D3D12 semantics MSC only provides on request: robust buffer access, the min-LOD clamp and
            // LOD bias we encode in descriptors, and IEEE NaN/Inf behaviour (MSC 4 optimises it away
            // by default). M4DX_MSC_FLAGS overrides (bit values of IRCompatibilityFlags).
            let flags = std::env::var("M4DX_MSC_FLAGS").ok().and_then(|v| v.parse::<u32>().ok()).unwrap_or(
                IRCompatibilityFlagBoundsCheck as u32
                    | IRCompatibilityFlagTextureMinLODClamp as u32
                    | IRCompatibilityFlagSamplerLODBias as u32
                    | IRCompatibilityFlagDisableNanInfOptimization as u32,
            );
            l.IRCompilerSetCompatibilityFlags(compiler, flags as _);
            // Pixel shaders: render targets with integer formats (MSC bitcasts float outputs to them).
            l.IRCompilerSetIntRTMask(compiler, int_rt_mask);
            if dual_source {
                l.IRCompilerSetDualSourceBlendingConfiguration(compiler, IRDualSourceBlendingConfigurationForceEnabled);
            }
            let input = l.IRObjectCreateFromDXIL(dxil.as_ptr(), dxil.len(), IRBytecodeOwnershipNone);
            let mut err: *mut IRError = std::ptr::null_mut();
            let out = l.IRCompilerAllocCompileAndLink(compiler, std::ptr::null(), input, &mut err);
            let result = if out.is_null() {
                Err(self.error_string(err))
            } else {
                let stage = l.IRObjectGetMetalIRShaderStage(out);
                let lib = l.IRMetalLibBinaryCreate();
                let ok = l.IRObjectGetMetalLibBinary(out, stage, lib);
                let mut metallib = Vec::new();
                if ok {
                    let n = l.IRMetalLibGetBytecodeSize(lib);
                    metallib.resize(n, 0);
                    l.IRMetalLibGetBytecode(lib, metallib.as_mut_ptr());
                }
                l.IRMetalLibBinaryDestroy(lib);
                let refl = l.IRShaderReflectionCreate();
                let (mut entry_point, mut reflection_json) = (String::new(), String::new());
                let mut tg_size = [1u32; 3];
                if l.IRObjectGetReflection(out, stage, refl) {
                    let ep = l.IRShaderReflectionGetEntryPointFunctionName(refl);
                    if !ep.is_null() {
                        entry_point = CStr::from_ptr(ep).to_string_lossy().into_owned();
                    }
                    if stage == IRShaderStageCompute {
                        let mut cs: IRVersionedCSInfo = std::mem::zeroed();
                        if l.IRShaderReflectionCopyComputeInfo(refl, IRReflectionVersion_1_0, &mut cs) {
                            tg_size = cs.__bindgen_anon_1.info_1_0.tg_size;
                            l.IRShaderReflectionReleaseComputeInfo(&mut cs);
                        }
                    }
                    let js = l.IRShaderReflectionCopyJSONString(refl);
                    if !js.is_null() {
                        reflection_json = CStr::from_ptr(js).to_string_lossy().into_owned();
                        l.IRShaderReflectionFreeString(js);
                    }
                }
                l.IRShaderReflectionDestroy(refl);
                l.IRObjectDestroy(out);
                if ok { Ok(Converted { metallib, stage, entry_point, reflection_json, tg_size }) } else { Err("no metallib produced".into()) }
            };
            l.IRObjectDestroy(input);
            l.IRCompilerDestroy(compiler);
            result
        }
    }
}
