// SPDX-License-Identifier: LGPL-3.0-or-later
//! Apple Metal Shader Converter (DXIL -> Metal IR), loaded at runtime.
//!
//! The dylib is found via `$M4DX_MSC_PATH` (file or directory), then the development toolchain
//! path, then MSC's default install location. A missing MSC is a clear error, not a load failure.
//!
//! `M4DX_MSC_PATH` is also how experiments load another MSC release (research/msc3_vs_msc4.md:
//! `M4DX_MSC_PATH=~/Developer/toolchains/msc-3.0/lib`). When it is set, only that dylib is tried (an
//! A/B arm must never fall back to the default converter silently).
//!
//! Whichever path it comes from, the loaded dylib's version is detected (`detect_pre4`) and logged once
//! (`m4dx: msc: <path> (version 4.x|pre-4.0, pre4=yes|no)`). A pre-4.0 dylib (e.g. MSC 3.0.x, whose
//! installer puts it in /usr/local/lib) gets the 4.0-only compatibility flags masked out (`compat_flags`)
//! and unbounded descriptor ranges clamped (`range_count`). The bindings are generated from the 4.0b3
//! headers; MSC 3.0's dylib exports every function they declare but one.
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
    /// Older than 4.0 (see `detect_pre4`; `M4DX_MSC_PRE4=0|1` overrides).
    pub pre4: bool,
}
// The MSC C API is documented as usable from multiple threads with separate compiler objects.
unsafe impl Send for Msc {}
unsafe impl Sync for Msc {}

static MSC: OnceLock<Result<Msc, String>> = OnceLock::new();

/// `M4DX_MSC_PATH` as a dylib path (a directory means its libmetalirconverter.dylib).
fn override_path() -> Option<PathBuf> {
    let p = PathBuf::from(std::env::var_os("M4DX_MSC_PATH").filter(|v| !v.is_empty())?);
    Some(if p.is_dir() { p.join("libmetalirconverter.dylib") } else { p })
}

/// Whether a loaded MSC dylib predates 4.0. MSC has no runtime version query (ir_version.h's
/// IR_VERSION_* are header macros; the dylib's current version is 0.0.0 and it embeds no version string),
/// and the functions M4DX calls are the same in 3.0 and 4.0b3, so this looks for the one C symbol only 4.0
/// exports: `IRCompilerSetNodeShaderDescriptorOverrides` (3.0.6 exports every other `IR*` symbol of
/// 4.0b3; the 4.0b3 header doesn't declare it, so it is looked up here rather than through the bindings).
pub fn detect_pre4(lib: &libloading::Library) -> bool {
    unsafe { lib.get::<unsafe extern "C" fn()>(b"IRCompilerSetNodeShaderDescriptorOverrides\0") }.is_err()
}

/// Opens an MSC dylib: its bindings and whether it predates 4.0 (`detect_pre4`, no environment override).
unsafe fn open(path: &std::path::Path) -> Result<(MscLib, bool), libloading::Error> {
    let lib = unsafe { libloading::Library::new(path) }?;
    let pre4 = detect_pre4(&lib);
    Ok((unsafe { MscLib::from_library(lib) }?, pre4))
}

/// `M4DX_MSC_PRE4=0|1`: overrides `detect_pre4` (any value but 1 means 0).
fn pre4_override() -> Option<bool> {
    std::env::var("M4DX_MSC_PRE4").ok().map(|v| v == "1")
}

fn candidates() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(p) = override_path() {
        // An explicit choice: no fallback to another converter.
        return vec![p];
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
            match unsafe { open(&path) } {
                Ok((lib, detected)) => {
                    let forced = pre4_override();
                    let pre4 = forced.unwrap_or(detected);
                    eprintln!(
                        "m4dx: msc: {} (version {}, pre4={}{})",
                        path.display(),
                        if detected { "pre-4.0" } else { "4.x" },
                        if pre4 { "yes" } else { "no" },
                        match forced {
                            Some(f) => format!(", forced by M4DX_MSC_PRE4={}", f as u8),
                            None => String::new(),
                        }
                    );
                    return Ok(Msc { lib, path, pre4 });
                }
                Err(e) => last = format!("{}: {e}", path.display()),
            }
        }
        if let Some(p) = override_path().filter(|p| !p.exists()) {
            last = format!("{}: no such file", p.display());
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
    /// Geometry/tessellation emulation only: the synthesized stage-in function (vertex shaders).
    pub stage_in: Option<Vec<u8>>,
    /// Vertex shaders: size of one output vertex (the GS/HS input stride under emulation).
    pub vs_output_size: u32,
    pub gs: Option<GsInfo>,
    pub hs: Option<HsInfo>,
    pub ds: Option<DsInfo>,
}

#[derive(Clone, Copy, Debug)]
pub struct GsInfo {
    pub input_primitive: u32,
    pub max_input_primitives_per_mesh_threadgroup: u32,
    pub instance_count: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct HsInfo {
    pub max_patches_per_object_threadgroup: u32,
    pub max_object_threads_per_patch: u32,
    pub input_control_point_count: u32,
    pub output_control_point_count: u32,
    pub tessellator_output_primitive: u32,
    pub max_tessellation_factor: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct DsInfo {
    pub max_input_prims_per_mesh_threadgroup: u32,
    pub input_control_point_count: u32,
}

/// Conversion options beyond the root signature.
#[derive(Default, Clone, Copy)]
pub struct Options<'a> {
    /// Pixel shaders: render targets with integer formats.
    pub int_rt_mask: u8,
    pub dual_source: bool,
    /// Geometry/tessellation emulation: Some(IRInputTopology of the pipeline). Every stage of an
    /// emulated pipeline is compiled with it.
    pub emulation: Option<u32>,
    /// Vertex shaders under emulation: the input layout to synthesize the stage-in function from.
    pub stage_in: Option<&'a IRVersionedInputLayoutDescriptor>,
    /// Pixel shaders: the pipeline's SampleMask, when it excludes some of its samples (Metal has
    /// no pipeline sample mask; MSC ANDs it into the fragment's coverage output).
    pub sample_mask: Option<u32>,
    /// Pixel shaders: the pipeline's sample count (SampleDesc.Count), for the DXIL rewrite of
    /// GetRenderTargetSampleCount (dxilconv::rw::RT_SAMPLES). Not an MSC option.
    pub rt_samples: Option<u32>,
    /// The last stage before the rasterizer of a pipeline using SV_CullDistance: its cull
    /// distances become clip distances (dxilconv::rw::CULL_TO_CLIP). Not an MSC option.
    pub cull_to_clip: bool,
    /// Bypass the MSC cache (pipeline.rs caches the result under its own, pre-rewrite key).
    pub no_cache: bool,
}

/// MSC compatibility flags: D3D12 semantics MSC only provides on request (see convert_inner).
pub(crate) fn compat_flags() -> u32 {
    let flags = std::env::var("M4DX_MSC_FLAGS").ok().and_then(|v| v.parse::<u32>().ok()).unwrap_or(
        IRCompatibilityFlagBoundsCheck as u32
            | IRCompatibilityFlagTextureMinLODClamp as u32
            | IRCompatibilityFlagSamplerLODBias as u32
            | IRCompatibilityFlagDisableNanInfOptimization as u32,
    ) | position_invariance() | tg_coherency();
    match get() {
        Ok(m) if m.pre4 => pre4_flags(flags),
        _ => flags,
    }
}

/// M4DX_POSITION_INVARIANCE=1: IRCompatibilityFlagPositionInvariance, so that two vertex shaders computing a
/// position with the same operations produce bit-identical results, as D3D12 drivers do. Games that draw a mesh in a
/// depth pre-pass with one vertex shader and again with another under D3D12_COMPARISON_FUNC_EQUAL (HZD: rocks,
/// cliffs, terrain, structures) lose the pixels where the two differ by an ulp; research/popping.md. Opt-in
/// (unset: flags and shader cache keys as before).
fn position_invariance() -> u32 {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *V.get_or_init(|| std::env::var("M4DX_POSITION_INVARIANCE").is_ok_and(|v| v.trim() == "1")) {
        IRCompatibilityFlagPositionInvariance as u32
    } else {
        0
    }
}

/// M4DX_TG_COHERENCY=1: IRCompatibilityFlagEnsureTGMemoryCoherency (MSC 4.0+), barriers so that threadgroup
/// memory accesses are observed in program order within a simdgroup, as D3D12 shaders assume within a wave
/// (groupshared counters and prefix sums without GroupMemoryBarrier). Without it the M2 Pro (Apple8) lost a
/// 64-entry group of HZD's async-compute culling list in 2 of 3 replays of one frame and reduced floats in a
/// nondeterministic order; research/popping.md. Opt-in (unset: flags and shader cache keys as before); a pre-4.0
/// MSC drops it (pre4_flags).
fn tg_coherency() -> u32 {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *V.get_or_init(|| std::env::var("M4DX_TG_COHERENCY").is_ok_and(|v| v.trim() == "1")) {
        IRCompatibilityFlagEnsureTGMemoryCoherency as u32
    } else {
        0
    }
}

/// Flags 4.0 added, which a pre-4.0 MSC doesn't define: DisableNanInfOptimization (pre-4.0 never applies
/// the NaN/Inf optimisation, so dropping it keeps the same semantics; MSC 4 user manual, "NaN/Inf
/// optimization") and EnsureTGMemoryCoherency.
const FLAGS_SINCE_4: u32 = IRCompatibilityFlagDisableNanInfOptimization as u32 | IRCompatibilityFlagEnsureTGMemoryCoherency as u32;

fn pre4_flags(flags: u32) -> u32 {
    let kept = flags & !FLAGS_SINCE_4;
    if kept != flags {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| eprintln!("m4dx: pre-4.0 MSC: compatibility flags {flags:#x} -> {kept:#x} (4.0-only bits dropped)"));
    }
    kept
}

/// NumDescriptors of a root-signature descriptor range as handed to MSC. A pre-4.0 MSC rejects every
/// shader resource in an unbounded range (UINT_MAX descriptors) whose base register isn't 0 ("Resource SRV
/// in space 7 register 5 in shader IR is not referenced by the root signature" for HZD's `t4+UINT_MAX`
/// tables; `s0+UINT_MAX` is accepted): its coverage test wraps at base + count. For it an unbounded range
/// becomes `UINT_MAX - base` descriptors, the most that don't wrap. Layout-neutral: D3D12 only allows an
/// unbounded range last in its table's offset order, and MSC doesn't bound table indices. 4.x: unchanged.
pub fn range_count(base: u32, count: u32) -> u32 {
    match get() {
        Ok(m) if m.pre4 && count == u32::MAX && base > 0 => {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| eprintln!("m4dx: pre-4.0 MSC: unbounded descriptor ranges with a nonzero base register clamped to UINT_MAX - base"));
            u32::MAX - base
        }
        _ => count,
    }
}

/// Owns an IRRootSignature built from a descriptor; .1 hashes the descriptor (shader cache key).
pub struct RootSignature(pub *mut IRRootSignature, pub u64);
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

    pub fn root_signature(&self, desc: &IRVersionedRootSignatureDescriptor, hash: u64) -> Result<RootSignature, String> {
        let mut err: *mut IRError = std::ptr::null_mut();
        let rs = unsafe { self.lib.IRRootSignatureCreateFromDescriptor(desc, &mut err) };
        if rs.is_null() { Err(self.error_string(err)) } else { Ok(RootSignature(rs, hash)) }
    }

    /// Converts one DXIL shader. `root_sig` = None uses the root signature embedded in the DXIL, if any.
    pub fn convert(&self, dxil: &[u8], root_sig: Option<&RootSignature>, int_rt_mask: u8, dual_source: bool) -> Result<Converted, String> {
        self.convert_with(dxil, root_sig, &Options { int_rt_mask, dual_source, ..Default::default() })
    }

    pub fn convert_with(&self, dxil: &[u8], root_sig: Option<&RootSignature>, o: &Options) -> Result<Converted, String> {
        let key = if o.stage_in.is_some() || o.no_cache {
            None
        } else {
            crate::shader_cache::key(dxil, root_sig.map_or(0, |r| r.1), compat_flags(), o.int_rt_mask, o.dual_source, o.emulation, o.sample_mask)
        };
        if let Some(c) = key.and_then(|k| crate::stats::timed(crate::stats::MSC_CACHE_LOAD, || crate::shader_cache::load(k))) {
            crate::stats::count(crate::stats::MSC_CACHE_HIT, 1);
            return Ok(c);
        }
        let r = crate::stats::timed(crate::stats::MSC, || self.convert_inner(dxil, root_sig, o));
        if let (Some(k), Ok(c)) = (key, &r) {
            crate::shader_cache::store(k, c);
        }
        r
    }

    fn convert_inner(&self, dxil: &[u8], root_sig: Option<&RootSignature>, o: &Options) -> Result<Converted, String> {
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
            let flags = compat_flags();
            l.IRCompilerSetCompatibilityFlags(compiler, flags as _);
            // Pixel shaders: render targets with integer formats (MSC bitcasts float outputs to them).
            l.IRCompilerSetIntRTMask(compiler, o.int_rt_mask);
            if let Some(m) = o.sample_mask {
                l.IRCompilerSetSampleMask(compiler, m);
            }
            if o.dual_source {
                l.IRCompilerSetDualSourceBlendingConfiguration(compiler, IRDualSourceBlendingConfigurationForceEnabled);
            }
            if let Some(topology) = o.emulation {
                l.IRCompilerEnableGeometryAndTessellationEmulation(compiler, true);
                l.IRCompilerSetInputTopology(compiler, topology as _);
                if o.stage_in.is_some() {
                    l.IRCompilerSetStageInGenerationMode(compiler, IRStageInCodeGenerationModeUseSeparateStageInFunction);
                }
            }
            let input = l.IRObjectCreateFromDXIL(dxil.as_ptr(), dxil.len(), IRBytecodeOwnershipNone);
            let mut err: *mut IRError = std::ptr::null_mut();
            let out = l.IRCompilerAllocCompileAndLink(compiler, std::ptr::null(), input, &mut err);
            let result = if out.is_null() {
                Err(self.error_string(err))
            } else {
                let stage = l.IRObjectGetMetalIRShaderStage(out);
                let metallib = self.metallib(out, stage);
                let refl = l.IRShaderReflectionCreate();
                let mut c = Converted {
                    metallib: metallib.clone().unwrap_or_default(),
                    stage,
                    entry_point: String::new(),
                    reflection_json: String::new(),
                    tg_size: [1; 3],
                    stage_in: None,
                    vs_output_size: 0,
                    gs: None,
                    hs: None,
                    ds: None,
                };
                let mut stage_in_err = None;
                if l.IRObjectGetReflection(out, stage, refl) {
                    let ep = l.IRShaderReflectionGetEntryPointFunctionName(refl);
                    if !ep.is_null() {
                        c.entry_point = CStr::from_ptr(ep).to_string_lossy().into_owned();
                    }
                    if stage == IRShaderStageCompute {
                        let mut cs: IRVersionedCSInfo = std::mem::zeroed();
                        if l.IRShaderReflectionCopyComputeInfo(refl, IRReflectionVersion_1_0, &mut cs) {
                            c.tg_size = cs.__bindgen_anon_1.info_1_0.tg_size;
                            l.IRShaderReflectionReleaseComputeInfo(&mut cs);
                        }
                    }
                    if stage == IRShaderStageVertex {
                        let mut vs: IRVersionedVSInfo = std::mem::zeroed();
                        if l.IRShaderReflectionCopyVertexInfo(refl, IRReflectionVersion_1_0, &mut vs) {
                            c.vs_output_size = vs.__bindgen_anon_1.info_1_0.vertex_output_size_in_bytes;
                            l.IRShaderReflectionReleaseVertexInfo(&mut vs);
                        }
                        if let Some(layout) = o.stage_in {
                            let bin = l.IRMetalLibBinaryCreate();
                            if l.IRMetalLibSynthesizeStageInFunction(compiler, refl, layout, bin) {
                                let n = l.IRMetalLibGetBytecodeSize(bin);
                                let mut v = vec![0u8; n];
                                l.IRMetalLibGetBytecode(bin, v.as_mut_ptr());
                                c.stage_in = Some(v);
                            } else {
                                stage_in_err = Some("stage-in function synthesis failed");
                            }
                            l.IRMetalLibBinaryDestroy(bin);
                        }
                    }
                    if stage == IRShaderStageGeometry {
                        let mut gs: IRVersionedGSInfo = std::mem::zeroed();
                        if l.IRShaderReflectionCopyGeometryInfo(refl, IRReflectionVersion_1_0, &mut gs) {
                            let g = &gs.__bindgen_anon_1.info_1_0;
                            c.gs = Some(GsInfo {
                                input_primitive: g.input_primitive as u32,
                                max_input_primitives_per_mesh_threadgroup: g.max_input_primitives_per_mesh_threadgroup,
                                instance_count: g.instance_count,
                            });
                            l.IRShaderReflectionReleaseGeometryInfo(&mut gs);
                        }
                    }
                    if stage == IRShaderStageHull {
                        let mut hs: IRVersionedHSInfo = std::mem::zeroed();
                        if l.IRShaderReflectionCopyHullInfo(refl, IRReflectionVersion_1_0, &mut hs) {
                            let h = &hs.__bindgen_anon_1.info_1_0;
                            c.hs = Some(HsInfo {
                                max_patches_per_object_threadgroup: h.max_patches_per_object_threadgroup,
                                max_object_threads_per_patch: h.max_object_threads_per_patch,
                                input_control_point_count: h.input_control_point_count,
                                output_control_point_count: h.output_control_point_count,
                                tessellator_output_primitive: h.tessellator_output_primitive as u32,
                                max_tessellation_factor: h.max_tessellation_factor,
                            });
                            l.IRShaderReflectionReleaseHullInfo(&mut hs);
                        }
                    }
                    if stage == IRShaderStageDomain {
                        let mut ds: IRVersionedDSInfo = std::mem::zeroed();
                        if l.IRShaderReflectionCopyDomainInfo(refl, IRReflectionVersion_1_0, &mut ds) {
                            let d = &ds.__bindgen_anon_1.info_1_0;
                            c.ds = Some(DsInfo {
                                max_input_prims_per_mesh_threadgroup: d.max_input_prims_per_mesh_threadgroup,
                                input_control_point_count: d.input_control_point_count,
                            });
                            l.IRShaderReflectionReleaseDomainInfo(&mut ds);
                        }
                    }
                    let js = l.IRShaderReflectionCopyJSONString(refl);
                    if !js.is_null() {
                        c.reflection_json = CStr::from_ptr(js).to_string_lossy().into_owned();
                        l.IRShaderReflectionFreeString(js);
                    }
                }
                l.IRShaderReflectionDestroy(refl);
                l.IRObjectDestroy(out);
                match (metallib, stage_in_err) {
                    (None, _) => Err("no metallib produced".into()),
                    (_, Some(e)) => Err(e.into()),
                    _ => Ok(c),
                }
            };
            l.IRObjectDestroy(input);
            l.IRCompilerDestroy(compiler);
            result
        }
    }

    unsafe fn metallib(&self, obj: *mut IRObject, stage: IRShaderStage) -> Option<Vec<u8>> {
        let l = &self.lib;
        unsafe {
            let lib = l.IRMetalLibBinaryCreate();
            let ok = l.IRObjectGetMetalLibBinary(obj, stage, lib);
            let mut v = Vec::new();
            if ok {
                v.resize(l.IRMetalLibGetBytecodeSize(lib), 0);
                l.IRMetalLibGetBytecode(lib, v.as_mut_ptr());
            }
            l.IRMetalLibBinaryDestroy(lib);
            ok.then_some(v)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Detection on both official dylibs, when the development toolchains are installed (each one is
    /// skipped otherwise). Loads them directly, independent of `get()` and the environment.
    #[test]
    fn detect_pre4_on_official_dylibs() {
        let Some(home) = std::env::var_os("HOME") else { return };
        let tc = PathBuf::from(home).join("Developer/toolchains");
        for (dir, want) in [("msc-3.0", true), ("msc-4.0b3", false)] {
            let p = tc.join(dir).join("lib/libmetalirconverter.dylib");
            if !p.exists() {
                eprintln!("skip {}: not installed", p.display());
                continue;
            }
            let (lib, pre4) = unsafe { open(&p) }.unwrap_or_else(|e| panic!("{}: {e}", p.display()));
            assert_eq!(pre4, want, "{}", p.display());
            // The bindings' other entry points resolve in both (dynamic_link_require_all(false)).
            assert!(lib.IRCompilerCreate.is_ok() && lib.IRObjectGetMetalLibBinary.is_ok(), "{}", p.display());
        }
    }
}
