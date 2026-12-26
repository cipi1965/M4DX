// SPDX-License-Identifier: LGPL-3.0-or-later
//! DXBC -> DXIL through Microsoft's dxilconv (DirectXShaderCompiler, NCSA), built for macOS by
//! `tools/dxilconv/build.sh` (never the copy bundled in D3DMetal/GPTK). Loaded at runtime from
//! `$M4DX_DXILCONV_PATH` (file or directory), else the copy `tools/build.sh` staged next to
//! m4dxbridge.so (the one built from this tree's `dxilconv-unix.patch`), else the development
//! toolchain path. Among the last two, a library without the typed-pad rewrite and
//! `m4dx_dxil_rewrite` (an old build) is used only when no other candidate has them, with a warning:
//! without the typed pad, typed buffer views at unaligned elements read the wrong elements.
//!
//! Shader model 5.x bytecode (FXC, D3DCompile) has `SHDR`/`SHEX` parts and no `DXIL` part.
use std::ffi::{CStr, c_char, c_void};
use std::path::PathBuf;
use std::sync::OnceLock;

type ConvertFn = unsafe extern "C" fn(*const c_void, u32, *mut *mut c_void, *mut u32, *mut *mut c_char) -> i32;
type FreeFn = unsafe extern "C" fn(*mut c_void);
type TypedPadFn = unsafe extern "C" fn(*const c_void, u32, *mut *mut c_void, *mut u32, *mut u32, *mut *mut c_char) -> i32;
type CapsFn = unsafe extern "C" fn() -> u32;
type SetStereoFn = unsafe extern "C" fn(*const f32);
type RewriteFn =
    unsafe extern "C" fn(*const c_void, u32, u32, *const u32, u32, *mut *mut c_void, *mut u32, *mut u32, *mut u32, *mut *mut c_char) -> i32;

struct DxilConv {
    _lib: libloading::Library,
    convert: ConvertFn,
    free: FreeFn,
    typed_pad: Option<TypedPadFn>,
    rewrite: Option<RewriteFn>,
    set_stereo: Option<SetStereoFn>,
    /// The rewrites this build has (`m4dx_dxil_rewrite_caps`; older builds: the first four).
    caps: u32,
    path: PathBuf,
}
unsafe impl Send for DxilConv {}
unsafe impl Sync for DxilConv {}

static CONV: OnceLock<Result<DxilConv, String>> = OnceLock::new();

/// The directory of the loaded m4dxbridge.so (or of the binary this module is linked into).
fn own_dir() -> Option<PathBuf> {
    #[repr(C)]
    struct DlInfo {
        fname: *const c_char,
        fbase: *mut c_void,
        sname: *const c_char,
        saddr: *mut c_void,
    }
    unsafe extern "C" {
        fn dladdr(addr: *const c_void, info: *mut DlInfo) -> i32;
    }
    let mut info = DlInfo { fname: std::ptr::null(), fbase: std::ptr::null_mut(), sname: std::ptr::null(), saddr: std::ptr::null_mut() };
    if unsafe { dladdr(own_dir as *const c_void, &mut info) } == 0 || info.fname.is_null() {
        return None;
    }
    let path = PathBuf::from(unsafe { CStr::from_ptr(info.fname) }.to_string_lossy().into_owned());
    path.parent().map(|d| d.to_path_buf())
}

/// Where libdxilconv is looked for, in order, and whether each was named explicitly
/// (`$M4DX_DXILCONV_PATH`: used even when it lacks rewrites).
fn candidates() -> Vec<(PathBuf, bool)> {
    let name = "libdxilconv.dylib";
    let mut v = Vec::new();
    if let Ok(p) = std::env::var("M4DX_DXILCONV_PATH") {
        let p = PathBuf::from(p);
        v.push((if p.is_dir() { p.join(name) } else { p }, true));
    }
    if let Some(d) = own_dir() {
        v.push((d.join(name), false));
    }
    if let Ok(home) = std::env::var("HOME") {
        let arch = if cfg!(target_arch = "x86_64") { "x86_64" } else { "arm64" };
        v.push((PathBuf::from(home).join(format!("Developer/toolchains/dxilconv-{arch}/{name}")), false));
    }
    v
}

fn open(path: &std::path::Path) -> Result<DxilConv, String> {
    let lib = unsafe { libloading::Library::new(path) }.map_err(|e| format!("{}: {e}", path.display()))?;
    unsafe {
        let convert = *lib.get::<ConvertFn>(b"m4dx_dxbc_to_dxil\0").map_err(|e| format!("{}: {e}", path.display()))?;
        let free = *lib.get::<FreeFn>(b"m4dx_dxilconv_free\0").map_err(|e| format!("{}: {e}", path.display()))?;
        let typed_pad = lib.get::<TypedPadFn>(b"m4dx_dxil_typed_pad\0").ok().map(|f| *f);
        let rewrite = lib.get::<RewriteFn>(b"m4dx_dxil_rewrite\0").ok().map(|f| *f);
        let set_stereo = lib.get::<SetStereoFn>(b"m4dx_dxil_set_stereo\0").ok().map(|f| *f);
        let caps = match lib.get::<CapsFn>(b"m4dx_dxil_rewrite_caps\0") {
            Ok(f) => f(),
            // Builds before m4dx_dxil_rewrite_caps: the first four rewrites, or only the typed pad.
            Err(_) if rewrite.is_some() => rw::TYPED_PAD | rw::VIEW_ID | rw::CALC_LOD | rw::RAW_BOUNDS,
            Err(_) if typed_pad.is_some() => rw::TYPED_PAD,
            Err(_) => 0,
        };
        Ok(DxilConv { _lib: lib, convert, free, typed_pad, rewrite, set_stereo, caps, path: path.to_path_buf() })
    }
}

impl DxilConv {
    /// Has the typed-pad rewrite and `m4dx_dxil_rewrite` (any build since 2026-12-05).
    fn complete(&self) -> bool {
        self.typed_pad.is_some() && self.rewrite.is_some()
    }
}

fn yes(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

fn get() -> Result<&'static DxilConv, &'static str> {
    CONV.get_or_init(|| {
        let mut last = String::from("not found");
        let mut fallback: Option<DxilConv> = None;
        let mut chosen = None;
        for (path, explicit) in candidates() {
            if !path.exists() {
                if explicit {
                    eprintln!("m4dx: dxilconv: M4DX_DXILCONV_PATH {} does not exist, trying the next candidate", path.display());
                }
                continue;
            }
            match open(&path) {
                Ok(c) if explicit || c.complete() => {
                    chosen = Some(c);
                    break;
                }
                Ok(c) => {
                    eprintln!(
                        "m4dx: dxilconv: skipping {} (typed_pad {}, rewrite {}): an old build, trying the next candidate",
                        path.display(),
                        yes(c.typed_pad.is_some()),
                        yes(c.rewrite.is_some())
                    );
                    fallback.get_or_insert(c);
                }
                Err(e) => last = e,
            }
        }
        let Some(c) = chosen.or(fallback) else {
            let e = format!("dxilconv not available ({last}); build it with tools/dxilconv/build.sh or set M4DX_DXILCONV_PATH");
            eprintln!("m4dx: dxilconv: {e}");
            return Err(e);
        };
        eprintln!(
            "m4dx: dxilconv: {} caps 0x{:x} (typed_pad {}, rewrite {})",
            c.path.display(),
            c.caps,
            yes(c.typed_pad.is_some()),
            yes(c.rewrite.is_some())
        );
        if !c.complete() {
            eprintln!(
                "m4dx: WARNING: dxilconv: {} is an old build without {}: typed buffer views at unaligned offsets \
                 will read wrong data (objects disappear or flicker), and the other DXIL rewrites are off. Rebuild it \
                 with tools/dxilconv/build.sh and tools/build.sh (which stages it next to m4dxbridge.so).",
                c.path.display(),
                match (c.typed_pad.is_some(), c.rewrite.is_some()) {
                    (false, false) => "m4dx_dxil_typed_pad and m4dx_dxil_rewrite",
                    (false, true) => "m4dx_dxil_typed_pad",
                    _ => "m4dx_dxil_rewrite",
                }
            );
        } else if rw::ALL & !c.caps != 0 {
            eprintln!(
                "m4dx: warning: dxilconv: {} predates rewrites 0x{:x} of this M4DX build; rebuild it with tools/dxilconv/build.sh",
                c.path.display(),
                rw::ALL & !c.caps
            );
        }
        Ok(c)
    })
    .as_ref()
    .map_err(|e| e.as_str())
}

/// True when shaders get the typed-pad rewrite (rw::TYPED_PAD): without it typed buffer views at an
/// unaligned element read from the aligned address below (M4DX_DEVICE_TYPED_PAD).
pub fn typed_pad() -> bool {
    rewrite_flags() & rw::TYPED_PAD != 0
}

/// Identity of the loaded libdxilconv (path, size, mtime) for cache keys over pre-conversion bytecode;
/// empty when it isn't available.
pub fn identity() -> &'static [u8] {
    static ID: OnceLock<Vec<u8>> = OnceLock::new();
    ID.get_or_init(|| path().map_or(Vec::new(), crate::shader_cache::path_identity))
}

/// The loaded libdxilconv's path.
pub fn path() -> Option<&'static std::path::Path> {
    get().ok().map(|c| c.path.as_path())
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

/// DXIL rewrites before MSC (`m4dx_dxil_rewrite` in tools/dxilconv: `m4dx_rewrite.cpp`,
/// `m4dx_typed_pad.cpp`). Bits of the flags and of what was applied.
pub mod rw {
    /// Typed-buffer views at unaligned elements: add the element pad MSC 4.0b3 ignores.
    pub const TYPED_PAD: u32 = 1 << 0;
    /// `dx.op.viewID` (MSC rejects it) becomes 0: M4DX has no view instancing.
    pub const VIEW_ID: u32 = 1 << 1;
    /// CalculateLevelOfDetail in CS/MS/AS (MSC returns 0 there), computed from derivatives.
    pub const CALC_LOD: u32 = 1 << 2;
    /// Per-component bounds of raw- and structured-buffer vector loads/stores (MSC checks the
    /// start only).
    pub const RAW_BOUNDS: u32 = 1 << 3;
    /// GetRenderTargetSampleCount (MSC rejects it) becomes the PSO's sample count, passed in
    /// bits 8-15 of the flags (`rt_samples`).
    pub const RT_SAMPLES: u32 = 1 << 4;
    /// Texture1D/Texture1DArray SRVs and UAVs become Texture2D/Texture2DArray with y = 0: D3D12
    /// 1D textures are height-1 2D Metal textures (Metal 1D textures have no mips).
    pub const TEX1D_AS_2D: u32 = 1 << 5;
    /// SV_CullDistance outputs become SV_ClipDistance outputs (d >= 0 ? 1 : -tiny): Metal has no
    /// cull distances. Only for the last stage before the rasterizer (msc::Options::cull_to_clip).
    pub const CULL_TO_CLIP: u32 = 1 << 6;
    /// f32tof16 (`dx.op.legacyF32ToF16`) rounds toward zero as in D3D (MSC rounds to nearest).
    pub const F16_RTZ: u32 = 1 << 7;
    // Bits 8-15: the RT_SAMPLES count (never flags).
    /// An SRV's ResourceMinLODClamp (in the descriptor, relative to the view's first mip) also
    /// clamps SampleLevel, and a Load below it returns 0 (MSC applies it to implicit LODs only).
    pub const MIN_LOD: u32 = 1 << 16;
    /// Sampler border colours Metal lacks: float samples and gathers through descriptor-table
    /// samplers blend an opaque-white twin with the transparent-black sample by the border colour.
    /// Needs the hidden root-signature ranges (`pipeline::border_ranges`) and M4DX's sampler-heap
    /// shadow entries (d3d12_main.cpp, CreateSampler).
    pub const CUSTOM_BORDER: u32 = 1 << 17;
    /// With TYPED_PAD: a typed descriptor may name a view shared with other descriptors, its
    /// element offset and count in the size field; the shader adds the offset and checks the
    /// index against the count (MSC only bounds by the Metal view's width).
    pub const TYPED_BOUNDS: u32 = 1 << 19;
    /// With TYPED_PAD: typed loads of raw/structured descriptors (undefined in D3D12) read the
    /// view as R32 texels, as native drivers and vkd3d-proton do, instead of 0 (no texture view).
    pub const TYPED_UNTYPED: u32 = 1 << 21;
    /// Pixel shaders: ddx/ddy that an early return can skip move to the entry block (lanes that
    /// return leave the quad on Metal; D3D keeps them as helpers).
    pub const HOIST_DERIVS: u32 = 1 << 22;
    /// HS/DS/GS inputs that are SV_RenderTargetArrayIndex/SV_ViewportArrayIndex become arbitrary
    /// semantics: MSC 4.0b3 miscompiles them under GS/tessellation emulation (wrong value in the
    /// HS, AIR Metal can't load in the DS, a Metal compiler crash in the GS). Runs last.
    pub const STAGE_IO_SV: u32 = 1 << 24;
    /// M4DX_STEREO=sbs right-eye variants only (never in `ALL`): SV_Position.x of the last stage before
    /// the rasterizer gets the eye's disparity, x += w * K * clamp(1 - zpd / w, -pop, 1) (0 where w == 1),
    /// its parameters set per thread with `set_stereo`.
    pub const STEREO_SHIFT: u32 = 1 << 25;
    /// With STEREO_SHIFT: the other clip positions the shader outputs (the previous frame's, which TAA and
    /// motion blur subtract from the current one for velocity) get the same shift, each with its own w
    /// (#302). A float4 user output whose x and w read the rows of one matrix (cbuffer rows SV_Position
    /// also reads). The rewrite names the outputs it shifted in its note (`rewrite`).
    /// `M4DX_STEREO_PREV_SHIFT=0` leaves them alone (`stereo_prev`).
    pub const STEREO_PREV: u32 = 1 << 26;
    /// With RAW_BOUNDS (the default; `M4DX_RAW_BOUNDS=full` turns it off): structured-buffer accesses get the cheap form. Loads are
    /// left to MSC's start check, stores that don't fit whole are dropped whole (one compare and select, no
    /// branch). Exact for every defined D3D12 access: with the shader's stride equal to the view's, MSC's start
    /// check already bounds the whole element. Only a raw view (or one of another stride) read or written as
    /// structured (undefined) changes: the tail of a straddling load reads past the view, a straddling store
    /// writes nothing instead of its in-range components (never past the view). Raw accesses keep the
    /// per-component checks.
    pub const RAW_LITE: u32 = 1 << 27;
    /// Capability only (m4dx_dxil_rewrite_caps): STEREO_SHIFT takes zpd < 0 as depth-relative, -zpd times the near
    /// plane, from the vertex's own clip z (reversed Z: z = near; pop < 0 flags standard depth). Unit-free.
    pub const STEREO_REL: u32 = 1 << 28;
    /// DXBC shaders only: divisions without fast-math flags (`precise` maths) as a * (1/b) instead of MSC's IEEE division,
    /// and `rsq` as the hardware instruction, as D3D allows for DXBC (D3D11.3 functional spec 3.1.3.2, 22.10.19).
    pub const FAST_DIV: u32 = 1 << 29;
    /// A fence between a read of a typed UAV (texture or typed buffer) and a later write of the same UAV in the same shader:
    /// without it Metal now and then lets the read return the new value (research/uav_order.md).
    pub const UAV_ORDER: u32 = 1 << 30;
    pub const ALL: u32 = TYPED_PAD
        | VIEW_ID
        | CALC_LOD
        | RAW_BOUNDS
        | RT_SAMPLES
        | TEX1D_AS_2D
        | CULL_TO_CLIP
        | F16_RTZ
        | MIN_LOD
        | CUSTOM_BORDER
        | TYPED_BOUNDS
        | TYPED_UNTYPED
        | HOIST_DERIVS
        | STAGE_IO_SV
        | FAST_DIV
        | UAV_ORDER;
    /// Rewrites that cost GPU time in every shader using the feature they fix, for behaviour few
    /// games rely on: off unless their switch (`OPT_IN_ENV`) is `1`, or an explicit
    /// `M4DX_DXIL_REWRITE` mask names them.
    pub const OPT_IN: u32 = MIN_LOD | CUSTOM_BORDER | TYPED_BOUNDS | TYPED_UNTYPED | FAST_DIV | UAV_ORDER;
    /// The environment switch of each OPT_IN rewrite.
    pub const OPT_IN_ENV: &[(u32, &str)] = &[
        (MIN_LOD, "M4DX_MIN_LOD"),
        (CUSTOM_BORDER, "M4DX_CUSTOM_BORDER"),
        (TYPED_BOUNDS, "M4DX_TYPED_BOUNDS"),
        (TYPED_UNTYPED, "M4DX_TYPED_UNTYPED"),
        // Not a costly rewrite: opt-in until it has been played (same pictures in the replays).
        (FAST_DIV, "M4DX_FAST_DIV"),
        (UAV_ORDER, "M4DX_UAV_ORDER"),
    ];
    /// Register-space offset of CUSTOM_BORDER's hidden resources (M4DX_BORDER_SPACE).
    pub const BORDER_SPACE: u32 = 0x2000_0000;
    /// The sample-count field of the flags for RT_SAMPLES.
    pub fn rt_samples(count: u32) -> u32 {
        (count.clamp(1, 255)) << 8
    }
}

/// `flags` without the rewrites that don't fit the application's bytecode. FAST_DIV: D3D lets any DXBC division be a * (1/b), but
/// in DXIL only one with fast-math flags, which MSC already shortens. `M4DX_FAST_DIV=1` takes compute shaders only, `=2` every stage. With
/// `=1`, positions can only change through a buffer that a compute shader wrote; every pass that reads it sees the same values. Counts and
/// indices computed with a division can shift too (41 * (1/41) < 1, so a floor may be one lower): D3D allows that.
pub fn flags_for(flags: u32, code: &[u8]) -> u32 {
    static ALL_STAGES: OnceLock<bool> = OnceLock::new();
    flags_for_stages(flags, code, *ALL_STAGES.get_or_init(|| std::env::var("M4DX_FAST_DIV").is_ok_and(|v| v == "2")))
}

fn flags_for_stages(flags: u32, code: &[u8], all_stages: bool) -> u32 {
    if is_dxbc_bytecode(code) && (all_stages || is_dxbc_compute(code)) { flags } else { flags & !rw::FAST_DIV }
}

/// The program type of SM 4/5 bytecode is the upper half of its version token; 5 = compute.
fn is_dxbc_compute(code: &[u8]) -> bool {
    find_part(code, b"SHEX").or_else(|| find_part(code, b"SHDR")).is_some_and(|p| p.get(2..4) == Some(&[5, 0]))
}

/// The rewrites that run: all of them except the opt-in ones (`rw::OPT_IN`, each turned on by its
/// switch in `rw::OPT_IN_ENV` set to `1`), or exactly the mask in `M4DX_DXIL_REWRITE` (decimal or
/// 0x hex; it wins over the switches, so a mask that names an opt-in bit turns that rewrite on).
/// `M4DX_TYPED_PAD=0` still turns the typed pad off. RAW_LITE is on with RAW_BOUNDS unless an explicit mask leaves
/// it out; `M4DX_RAW_BOUNDS=full` keeps the per-component structured checks (the encoding before 2026-12-12),
/// `M4DX_RAW_BOUNDS=0` turns RAW_BOUNDS off (A/B only: drops D3D12's robust raw/structured buffer access).
/// An older dxilconv without
/// `m4dx_dxil_rewrite` only has the typed pad.
pub fn rewrite_flags() -> u32 {
    static FLAGS: OnceLock<u32> = OnceLock::new();
    *FLAGS.get_or_init(|| {
        let Ok(c) = get() else { return 0 };
        let opt_in = rw::OPT_IN_ENV
            .iter()
            .filter(|(bit, env)| std::env::var(env).is_ok_and(|v| v == "1" || (*bit == rw::FAST_DIV && v == "2")))
            .fold(0, |f, (bit, _)| f | bit);
        let default = (rw::ALL & !rw::OPT_IN) | opt_in;
        let mut f = match std::env::var("M4DX_DXIL_REWRITE") {
            Ok(v) => {
                let v = v.trim();
                let n = match v.strip_prefix("0x") {
                    Some(h) => u32::from_str_radix(h, 16),
                    None => v.parse(),
                };
                n.unwrap_or(default)
            }
            Err(_) => default,
        };
        if std::env::var("M4DX_TYPED_PAD").map(|v| v == "0").unwrap_or(false) {
            f &= !rw::TYPED_PAD;
        }
        let explicit_mask = std::env::var("M4DX_DXIL_REWRITE").is_ok();
        match std::env::var("M4DX_RAW_BOUNDS").as_deref().map(str::trim) {
            Ok("full") => f &= !rw::RAW_LITE,
            Ok("0") => f &= !(rw::RAW_BOUNDS | rw::RAW_LITE),
            Ok("lite") if f & rw::RAW_BOUNDS != 0 => f |= rw::RAW_LITE,
            // An explicit mask is the exact set: RAW_LITE only when it names the bit.
            _ if explicit_mask => {}
            // Unset (or anything else): `lite`, the default since 2026-12-12 (M2 Pro Returnal live A/B).
            _ if f & rw::RAW_BOUNDS != 0 => f |= rw::RAW_LITE,
            _ => {}
        }
        if c.rewrite.is_none() {
            f &= if c.typed_pad.is_some() { rw::TYPED_PAD } else { 0 };
        }
        // Off, an opt-in rewrite leaves shaders as without it. CUSTOM_BORDER off also leaves root
        // signatures and descriptors alone (the device reports it to the PE side,
        // M4DX_DEVICE_CUSTOM_BORDER).
        f & c.caps
    })
}

/// True when the loaded dxilconv has the stereo shift rewrite (rw::STEREO_SHIFT).
/// The loaded dxilconv takes a depth-relative zero-parallax distance (rw::STEREO_REL).
pub fn has_stereo_rel() -> bool {
    get().is_ok_and(|c| c.caps & rw::STEREO_REL != 0)
}

pub fn has_stereo() -> bool {
    get().is_ok_and(|c| c.rewrite.is_some() && c.set_stereo.is_some() && c.caps & rw::STEREO_SHIFT != 0)
}

/// rw::STEREO_PREV for the stereo variants: the loaded dxilconv has it and `M4DX_STEREO_PREV_SHIFT` isn't `0`.
pub fn stereo_prev() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let has = get().is_ok_and(|c| c.caps & rw::STEREO_PREV != 0);
        let off = std::env::var("M4DX_STEREO_PREV_SHIFT").is_ok_and(|v| v.trim() == "0");
        if !has {
            eprintln!("m4dx: stereo: this dxilconv has no STEREO_PREV rewrite: previous-frame clip positions stay unshifted (#302)");
        }
        has && !off
    })
}

/// The {K, zpd, pop, knee} of rw::STEREO_SHIFT for the next `rewrite` on this thread.
pub fn set_stereo(p: [f32; 4]) {
    if let Ok(c) = get() {
        if let Some(f) = c.set_stereo {
            unsafe { f(p.as_ptr()) };
        }
    }
}

/// True when shaders bound typed buffer accesses by the descriptor's element count, so the PE side
/// may share one texture-buffer view between small typed views (M4DX_DEVICE_TYPED_BOUNDS).
pub fn typed_bounds() -> bool {
    let need = rw::TYPED_PAD | rw::TYPED_BOUNDS;
    rewrite_flags() & need == need
}

/// True when D3D12 1D textures are created as height-1 2D textures: only when shaders get the
/// matching rewrite (rw::TEX1D_AS_2D in this dxilconv and not masked off by M4DX_DXIL_REWRITE).
/// Otherwise 1D textures stay Metal 1D textures (level 0 only).
pub fn tex1d_as_2d() -> bool {
    rewrite_flags() & rw::TEX1D_AS_2D != 0
}

/// Runs the DXIL rewrites in `flags` (`rw::*`). `root_descs` lists the root signature's root
/// descriptors as [DXIL resource class (0 SRV, 1 UAV, 2 CBV), space, register]: the raw-bounds
/// rewrite leaves handles that may be one alone (a root descriptor has no size). Returns the
/// rewritten container and the rewrites that changed it, or None when nothing changed.
pub fn rewrite(dxil: &[u8], flags: u32, root_descs: &[[u32; 3]]) -> Result<Option<(Vec<u8>, u32)>, String> {
    rewrite_noted(dxil, flags, root_descs).map(|(r, _)| r)
}

/// `rewrite`, plus the note a successful rewrite may leave (rw::STEREO_PREV: the outputs it shifted).
pub fn rewrite_noted(dxil: &[u8], flags: u32, root_descs: &[[u32; 3]]) -> Result<(Option<(Vec<u8>, u32)>, String), String> {
    let c = get()?;
    let (mut out, mut out_size, mut applied, mut unsupported, mut diag) = (std::ptr::null_mut(), 0u32, 0u32, 0u32, std::ptr::null_mut());
    let r = match (c.rewrite, c.typed_pad) {
        (Some(f), _) => unsafe {
            f(
                dxil.as_ptr() as *const c_void,
                dxil.len() as u32,
                flags,
                root_descs.as_ptr() as *const u32,
                root_descs.len() as u32,
                &mut out,
                &mut out_size,
                &mut applied,
                &mut unsupported,
                &mut diag,
            )
        },
        (None, Some(f)) if flags & rw::TYPED_PAD != 0 => {
            applied = rw::TYPED_PAD;
            unsafe { f(dxil.as_ptr() as *const c_void, dxil.len() as u32, &mut out, &mut out_size, &mut unsupported, &mut diag) }
        }
        _ => return Ok((None, String::new())),
    };
    let msg = if diag.is_null() {
        String::new()
    } else {
        let m = unsafe { CStr::from_ptr(diag) }.to_string_lossy().into_owned();
        unsafe { (c.free)(diag as *mut c_void) };
        m
    };
    if unsupported > 0 {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| eprintln!("m4dx: DXIL rewrite: {unsupported} uses left as they were in a shader (first case only logged)"));
    }
    if r < 0 {
        return Err(format!("DXIL rewrite failed: {msg}"));
    }
    if r == 0 || out.is_null() {
        return Ok((None, msg));
    }
    let v = unsafe { std::slice::from_raw_parts(out as *const u8, out_size as usize) }.to_vec();
    unsafe { (c.free)(out) };
    Ok((Some((v, applied)), msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// rw::STEREO_PREV on HLSL vertex shaders (needs a dxilconv with the pass and dxcompiler; skipped
    /// otherwise, e.g. with M4DX_DXILCONV_PATH unset and an older toolchain copy). Checks which outputs
    /// the rewrite shifts besides SV_Position, and that MSC still takes the result.
    fn prev_note(src: &str, flags: u32) -> Option<(String, u32)> {
        if !get().is_ok_and(|c| c.rewrite.is_some() && c.caps & rw::STEREO_PREV != 0) {
            eprintln!("skip: the loaded dxilconv has no STEREO_PREV");
            return None;
        }
        let dxil = match crate::dxc::compile(src, "vs_6_0") {
            Ok(d) => d,
            Err(e) => {
                eprintln!("skip: {e}");
                return None;
            }
        };
        set_stereo([0.0324, 4.0, 0.35, 1.0]);
        let (r, note) = rewrite_noted(&dxil, flags, &[]).expect("rewrite");
        let (out, applied) = r.expect("SV_Position shifted");
        assert!(applied & rw::STEREO_SHIFT != 0);
        if let Ok(m) = crate::msc::get() {
            m.convert_with(&out, None, &crate::msc::Options { no_cache: true, ..Default::default() }).expect("MSC takes the rewrite");
        }
        Some((note, applied))
    }

    /// Outputs named in a STEREO_PREV note ("stereo prev: o0 TEXCOORD0, o6 TEXCOORD5 (copy of SV_Position)").
    fn shifted(note: &str) -> Vec<String> {
        note.strip_prefix("stereo prev: ")
            .unwrap_or("")
            .split(", ")
            .filter(|o| o.starts_with('o') && o[1..].starts_with(|c: char| c.is_ascii_digit()))
            .filter_map(|o| o.split(' ').nth(1).map(str::to_string))
            .collect()
    }

    #[test]
    fn stereo_prev_row_major() {
        // HZD's layout: row_major matrices, mul(v, M); the previous view-projection next to the current
        // one. Decoys: world position (w = 1), a normal packed with world x, a light-space position
        // from another constant buffer, a colour from a dynamically indexed curve.
        let src = r#"
cbuffer View : register(b0) { row_major float4x4 ViewProj; row_major float4x4 PrevViewProj; float4 Fog; };
cbuffer Obj : register(b1) { row_major float4x3 World; row_major float4x3 PrevWorld; };
cbuffer Shadow : register(b2) { row_major float4x4 ShadowMat; };
cbuffer Curve : register(b3) { float4 Colors[16]; };
struct O {
  float4 prev : TEXCOORD0; float4 pos : SV_Position; float4 world : TEXCOORD1; float4 packed : TEXCOORD2;
  float4 shadow : TEXCOORD3; float4 color : TEXCOORD4; float4 cur : TEXCOORD5;
};
O main(float3 p : POSITION, float3 n : NORMAL, uint id : SV_VertexID) {
  O o;
  float3 wp = mul(float4(p, 1), World);
  float3 pwp = mul(float4(p, 1), PrevWorld);
  o.pos = mul(float4(wp, 1), ViewProj);
  o.prev = mul(float4(pwp, 1), PrevViewProj);
  o.world = float4(wp, 1);
  o.packed = float4(mul(n, (float3x3)World), wp.x);
  o.shadow = mul(float4(wp, 1), ShadowMat);
  o.color = Colors[id & 15] * Colors[(id >> 4) & 15].w;
  o.cur = o.pos;
  return o;
}"#;
        let Some((note, applied)) = prev_note(src, rw::STEREO_SHIFT | rw::STEREO_PREV) else { return };
        assert_eq!(shifted(&note), ["TEXCOORD0", "TEXCOORD5"], "{note}");
        assert!(note.contains("TEXCOORD5 (copy of SV_Position)"), "{note}");
        assert!(applied & rw::STEREO_PREV != 0);
        // Without the flag: SV_Position only, no note.
        let Some((note, applied)) = prev_note(src, rw::STEREO_SHIFT) else { return };
        assert!(note.is_empty() && applied & rw::STEREO_PREV == 0, "{note}");
    }

    #[test]
    fn stereo_prev_column_major() {
        // Default (column_major) packing: mul(M, v) reads one component of four registers per output
        // column (as row_major mul(v, M)); mul(v, M) reads one register per output column.
        let src = r#"
cbuffer View : register(b0) { float4x4 MVP; float4x4 PrevMVP; };
struct O { float4 pos : SV_Position; float4 prev : TEXCOORD0; float4 prev2 : TEXCOORD1; float4 vpos : TEXCOORD2; };
O main(float3 p : POSITION) {
  O o;
  o.pos = mul(MVP, float4(p, 1));
  o.prev = mul(PrevMVP, float4(p, 1));
  o.prev2 = mul(float4(p, 1), PrevMVP);
  o.vpos = float4(p * 2, p.x);
  return o;
}"#;
        let Some((note, _)) = prev_note(src, rw::STEREO_SHIFT | rw::STEREO_PREV) else { return };
        assert_eq!(shifted(&note), ["TEXCOORD0", "TEXCOORD1"], "{note}");
    }

    #[test]
    fn stereo_prev_instanced() {
        // Per-instance matrices in a constant-buffer array: rows instance * 8 + k.
        let src = r#"
struct Inst { row_major float4x4 Mvp; row_major float4x4 PrevMvp; };
cbuffer I : register(b0) { Inst Insts[64]; };
struct O { float4 pos : SV_Position; float4 prev : TEXCOORD0; };
O main(float3 p : POSITION, uint i : SV_InstanceID) {
  O o;
  o.pos = mul(float4(p, 1), Insts[i].Mvp);
  o.prev = mul(float4(p, 1), Insts[i].PrevMvp);
  return o;
}"#;
        let Some((note, _)) = prev_note(src, rw::STEREO_SHIFT | rw::STEREO_PREV) else { return };
        assert_eq!(shifted(&note), ["TEXCOORD0"], "{note}");
    }

    #[test]
    fn stereo_prev_none() {
        // No previous position (a depth-only or UI-like shader): SV_Position only, said in the note.
        let src = r#"
cbuffer View : register(b0) { row_major float4x4 ViewProj; };
struct O { float4 pos : SV_Position; float2 uv : TEXCOORD0; float4 col : COLOR0; };
O main(float3 p : POSITION, float2 uv : TEXCOORD0, float4 c : COLOR0) {
  O o; o.pos = mul(float4(p, 1), ViewProj); o.uv = uv; o.col = c; return o;
}"#;
        let Some((note, applied)) = prev_note(src, rw::STEREO_SHIFT | rw::STEREO_PREV) else { return };
        assert!(shifted(&note).is_empty() && note.contains("no previous-position output"), "{note}");
        assert!(applied & rw::STEREO_PREV == 0);
    }

    #[test]
    fn fast_div_only_strict_and_only_dxbc() {
        if !get().is_ok_and(|c| c.rewrite.is_some() && c.caps & rw::FAST_DIV != 0) {
            eprintln!("skip: the loaded dxilconv has no FAST_DIV");
            return;
        }
        for (q, want) in [("precise ", true), ("", false)] {
            let src = format!("float4 main(float4 p : POSITION) : SV_Position {{ {q}float4 o = float4(p.xyz / p.w, 1); return o; }}");
            let Ok(dxil) = crate::dxc::compile(&src, "vs_6_0") else {
                eprintln!("skip: no dxcompiler");
                return;
            };
            assert_eq!(flags_for_stages(rw::FAST_DIV | rw::F16_RTZ, &dxil, true), rw::F16_RTZ, "native DXIL keeps its divisions");
            let r = rewrite(&dxil, rw::FAST_DIV, &[]).expect("rewrite");
            assert_eq!(r.as_ref().is_some_and(|r| r.1 & rw::FAST_DIV != 0), want, "{q}");
            if let (Some((out, _)), Ok(m)) = (r, crate::msc::get()) {
                m.convert_with(&out, None, &crate::msc::Options { no_cache: true, ..Default::default() }).expect("MSC takes the rewrite");
            }
        }
    }

    /// Only a write that a read of the same typed UAV can precede gets the fence, in straight code, over a branch and round a loop.
    #[test]
    fn uav_order_only_after_a_read() {
        if !get().is_ok_and(|c| c.rewrite.is_some() && c.caps & rw::UAV_ORDER != 0) {
            eprintln!("skip: the loaded dxilconv has no UAV_ORDER");
            return;
        }
        for (what, body, want) in [
            ("buffer, read then write", "uint v = b[i]; b[i] = v + 1;", true),
            ("texture, read then write", "uint v = t[i.xx]; t[i.xx] = v + 1;", true),
            ("read in another block", "uint v = 0; if (i & 1) v = b[i]; b[0] = v;", true),
            ("round a loop", "uint v = 0; for (uint n = 0; n < i; n++) { b[n] = v; v += b[n + 1]; }", true),
            ("write only", "b[i] = i; t[i.xx] = i;", false),
            ("write then read", "b[i] = i; r.Store(0, b[i + 1]);", false),
            ("another UAV", "uint v = b[i]; t[i.xx] = v;", false),
            ("raw buffer", "uint v = r.Load(i * 4); r.Store(i * 4, v + 1);", false),
        ] {
            let src = format!("RWBuffer<uint> b : register(u0); RWTexture2D<uint> t : register(u1); RWByteAddressBuffer r : register(u2);\n[numthreads(8, 1, 1)] void main(uint i : SV_DispatchThreadID) {{ {body} }}");
            let Ok(dxil) = crate::dxc::compile(&src, "cs_6_0") else {
                eprintln!("skip: no dxcompiler");
                return;
            };
            let r = rewrite(&dxil, rw::UAV_ORDER, &[]).expect("rewrite");
            assert_eq!(r.as_ref().is_some_and(|r| r.1 & rw::UAV_ORDER != 0), want, "{what}");
            if let (Some((out, _)), Ok(m)) = (r, crate::msc::get()) {
                m.convert_with(&out, None, &crate::msc::Options { no_cache: true, ..Default::default() }).expect("MSC takes the rewrite");
            }
        }
    }

    #[test]
    fn fast_div_stages() {
        // A container with one SHEX part: version token 5.0 and the program type (0 pixel, 1 vertex, 5 compute).
        let dxbc = |kind: u8| {
            let mut c = b"DXBC".to_vec();
            c.extend_from_slice(&[0; 16]);
            for v in [1u32, 52, 1, 36] {
                c.extend_from_slice(&v.to_le_bytes());
            }
            c.extend_from_slice(b"SHEX");
            c.extend_from_slice(&8u32.to_le_bytes());
            c.extend_from_slice(&[0x50, 0, kind, 0, 2, 0, 0, 0]);
            c
        };
        let f = rw::FAST_DIV | rw::F16_RTZ;
        for (kind, one, two) in [(0, rw::F16_RTZ, f), (1, rw::F16_RTZ, f), (5, f, f)] {
            assert!(is_dxbc_bytecode(&dxbc(kind)));
            assert_eq!(flags_for_stages(f, &dxbc(kind), false), one, "=1, type {kind}");
            assert_eq!(flags_for_stages(f, &dxbc(kind), true), two, "=2, type {kind}");
        }
    }

    #[test]
    fn own_dir_is_this_binary_dir() {
        let d = own_dir().expect("dladdr found this module");
        let exe = std::env::current_exe().unwrap();
        assert_eq!(d.canonicalize().unwrap(), exe.parent().unwrap().canonicalize().unwrap());
    }

    #[test]
    fn bundled_copy_comes_before_the_toolchain() {
        let c = candidates();
        let own = c.iter().position(|(p, e)| !e && p.parent() == own_dir().as_deref()).expect("own dir candidate");
        let tc = c.iter().position(|(p, _)| p.to_string_lossy().contains("Developer/toolchains/dxilconv-"));
        assert!(tc.is_none_or(|t| t > own));
        assert!(c[..own].iter().all(|(_, e)| *e), "only M4DX_DXILCONV_PATH comes before the bundled copy");
    }
}
