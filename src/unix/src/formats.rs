// SPDX-License-Identifier: LGPL-3.0-or-later
//! DXGI_FORMAT -> MTLPixelFormat.
//!
//! TYPELESS formats map to one member of their family; views reinterpret them
//! (`MTLTextureUsagePixelFormatView`). Depth resources are created in a Metal depth format even when
//! the app made them TYPELESS, and their colour-typed SRVs read the depth texture directly.
use objc2_metal::MTLPixelFormat as F;

pub fn mtl_format(dxgi: u32) -> Option<F> {
    Some(match dxgi {
        1 | 2 => F::RGBA32Float,
        3 => F::RGBA32Uint,
        4 => F::RGBA32Sint,
        9 | 10 => F::RGBA16Float,
        11 => F::RGBA16Unorm,
        12 => F::RGBA16Uint,
        13 => F::RGBA16Snorm,
        14 => F::RGBA16Sint,
        15 | 16 => F::RG32Float,
        17 => F::RG32Uint,
        18 => F::RG32Sint,
        19 | 20 => F::Depth32Float_Stencil8, // R32G8X24_TYPELESS / D32_FLOAT_S8X24_UINT
        21 => F::Depth32Float,               // R32_FLOAT_X8X24_TYPELESS (depth view)
        22 => F::X32_Stencil8,               // X32_TYPELESS_G8X24_UINT (stencil view)
        23 | 24 => F::RGB10A2Unorm,
        25 => F::RGB10A2Uint,
        26 => F::RG11B10Float,
        27 | 28 => F::RGBA8Unorm,
        29 => F::RGBA8Unorm_sRGB,
        30 => F::RGBA8Uint,
        31 => F::RGBA8Snorm,
        32 => F::RGBA8Sint,
        33 | 34 => F::RG16Float,
        35 => F::RG16Unorm,
        36 => F::RG16Uint,
        37 => F::RG16Snorm,
        38 => F::RG16Sint,
        39 | 41 => F::R32Float,
        40 => F::Depth32Float,
        42 => F::R32Uint,
        43 => F::R32Sint,
        44 | 45 => F::Depth32Float_Stencil8, // no D24S8 on Apple GPUs
        46 => F::Depth32Float,               // R24_UNORM_X8_TYPELESS (depth view)
        47 => F::X32_Stencil8,               // X24_TYPELESS_G8_UINT (stencil view)
        48 | 49 => F::RG8Unorm,
        50 => F::RG8Uint,
        51 => F::RG8Snorm,
        52 => F::RG8Sint,
        53 | 54 => F::R16Float,
        55 => F::Depth16Unorm,
        56 => F::R16Unorm,
        57 => F::R16Uint,
        58 => F::R16Snorm,
        59 => F::R16Sint,
        60 | 61 => F::R8Unorm,
        62 => F::R8Uint,
        63 => F::R8Snorm,
        64 => F::R8Sint,
        65 => F::A8Unorm,
        67 => F::RGB9E5Float,
        70 | 71 => F::BC1_RGBA,
        72 => F::BC1_RGBA_sRGB,
        73 | 74 => F::BC2_RGBA,
        75 => F::BC2_RGBA_sRGB,
        76 | 77 => F::BC3_RGBA,
        78 => F::BC3_RGBA_sRGB,
        79 | 80 => F::BC4_RUnorm,
        81 => F::BC4_RSnorm,
        82 | 83 => F::BC5_RGUnorm,
        84 => F::BC5_RGSnorm,
        85 => F::B5G6R5Unorm,
        86 => F::BGR5A1Unorm,
        87 | 88 | 90 | 92 => F::BGRA8Unorm, // X8 variants: alpha ignored by the app
        91 | 93 => F::BGRA8Unorm_sRGB,
        94 | 95 => F::BC6H_RGBUfloat,
        96 => F::BC6H_RGBFloat,
        97 | 98 => F::BC7_RGBAUnorm,
        99 => F::BC7_RGBAUnorm_sRGB,
        115 => F::ABGR4Unorm,
        _ => return None,
    })
}

/// Format to create a texture in. TYPELESS resources that allow depth-stencil use become depth.
pub fn texture_format(dxgi: u32, depth_stencil: bool) -> Option<F> {
    if depth_stencil {
        match dxgi {
            39 => return Some(F::Depth32Float),             // R32_TYPELESS
            53 => return Some(F::Depth16Unorm),             // R16_TYPELESS
            44 | 19 => return Some(F::Depth32Float_Stencil8), // R24G8 / R32G8X24 TYPELESS
            _ => {}
        }
    }
    mtl_format(dxgi)
}

/// The component mapping (D3D12 Shader4ComponentMapping, 0 = default) an SRV in `dxgi` needs on top of the
/// app's `mapping`, where the Metal format doesn't hold the components D3D12 reads:
/// - B8G8R8X8 has no alpha, D3D12 reads 1; Metal's BGRA8 returns the X byte.
/// - B4G4R4A4 is B, G, R, A from the low bits up; the only 4-bit Metal format is ABGR4 (A, B, G, R), so D3D12's
///   R, G, B, A are in Metal's G, B, A, R. Not for `render_target` textures: the GPU writes those in Metal's
///   order, and an attachment can't be swizzled.
pub fn srv_mapping(dxgi: u32, mapping: u32, render_target: bool) -> u32 {
    const DEFAULT: u32 = 0x1688;
    let from: [u32; 4] = match dxgi {
        88 | 93 => [0, 1, 2, 5],
        115 if !render_target => [1, 2, 3, 0],
        _ => return mapping,
    };
    let m = if mapping == 0 { DEFAULT } else { mapping };
    (0..4).fold(m & !0xfff, |out, c| {
        let v = (m >> (3 * c)) & 7;
        out | from.get(v as usize).copied().unwrap_or(v) << (3 * c)
    })
}

pub fn is_depth(f: F) -> bool {
    matches!(f, F::Depth32Float | F::Depth16Unorm | F::Depth32Float_Stencil8 | F::X32_Stencil8)
}

/// Format of a view of a texture created as `base`. Colour views of depth textures read depth.
pub fn view_format(base: F, dxgi: u32) -> Option<F> {
    if is_depth(base) {
        return Some(match dxgi {
            22 | 47 => F::X32_Stencil8,
            _ => base,
        });
    }
    mtl_format(dxgi)
}

/// M4DX_TEX_USAGE_NARROW=<level>: MTLTextureUsagePixelFormatView (PFV) turns off lossless compression
/// of colour textures on Apple GPUs (research/tex_compression.md); 0 sets it on every texture (the old
/// path). Unset (or any other value) is level 1, the default since 2026-12-07 (NOTES.md); 2 and 3 stay
/// opt-in. Each level narrows a superset of the one below:
///
/// - **1 (safe, default):** fully typed render-target or depth-stencil textures without UNORDERED_ACCESS, when
///   no view D3D12 allows on them can be in another Metal format (`family_views_differ`). D3D12 lets
///   a fully typed resource be viewed only in its own format (M4DX reports
///   CastingFullyTypedFormatSupported and RelaxedFormatCasting as 0 and has no castable-format
///   resource creation), except depth formats, whose colour/stencil plane formats come from the
///   whole family: D24S8/D32S8 keep PFV (X32_Stencil8 stencil views), D32F/D16 don't need it (their
///   colour-typed SRVs read the depth texture as is). sRGB views need no PFV.
/// - **2:** also UAV-only colour textures (fully typed, or TYPELESS whose members differ only by sRGB:
///   B8G8R8A8/X8, BC1/2/3/7). ClearUnorderedAccessViewUint through a packed alias then stages through
///   a buffer (Encoder::clear_uav_staged); R9G9B9E5 keeps PFV (that path comes out shifted for it).
/// - **3:** also textures that are both RENDER_TARGET and UNORDERED_ACCESS. Misrenders HZD: a 320x200
///   RGBA16F RT+UAV history target is sampled by the very draw that renders to it, which works on
///   uncompressed memory and races when the target is compressed (research/tex_compression.md).
///
/// TYPELESS depth textures and textures only written by copies (almost all BC, which Metal never
/// compresses) keep PFV at every level. Fail-safes for what D3D12 doesn't allow but an app may do
/// anyway: device::reinterpret_check (logs), cross-format copies through a buffer (Encoder copy).
pub fn tex_usage_narrow() -> u8 {
    static V: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *V.get_or_init(|| match std::env::var("M4DX_TEX_USAGE_NARROW").as_deref() {
        Ok("0") => 0,
        Ok("2") => 2,
        Ok("3") => 3,
        _ => 1,
    })
}

/// The TYPELESS DXGI formats (resource formats whose views pick the type), including the partly
/// typeless depth/stencil plane formats.
pub fn is_typeless(dxgi: u32) -> bool {
    matches!(dxgi, 1 | 5 | 9 | 15 | 19 | 21 | 22 | 23 | 27 | 33 | 39 | 44 | 46 | 47 | 48 | 53 | 60 | 70 | 73 | 76 | 79 | 82 | 90 | 92 | 94 | 97)
}

/// The members of `dxgi`'s D3D12 format family (its TYPELESS group), `dxgi` alone if it has none.
pub fn family(dxgi: u32) -> std::ops::RangeInclusive<u32> {
    match dxgi {
        1..=4 => 1..=4,
        5..=8 => 5..=8,
        9..=14 => 9..=14,
        15..=18 => 15..=18,
        19..=22 => 19..=22,
        23..=25 => 23..=25,
        27..=32 => 27..=32,
        33..=38 => 33..=38,
        39..=43 => 39..=43,
        44..=47 => 44..=47,
        48..=52 => 48..=52,
        53..=59 => 53..=59,
        60..=64 => 60..=64,
        70..=72 => 70..=72,
        73..=75 => 73..=75,
        76..=78 => 76..=78,
        79..=81 => 79..=81,
        82..=84 => 82..=84,
        94..=96 => 94..=96,
        97..=99 => 97..=99,
        _ => dxgi..=dxgi,
    }
}

/// B8G8R8A8 (87, 90, 91) and B8G8R8X8 (88, 92, 93) aren't contiguous; `family` with these folded in.
fn family_members(dxgi: u32) -> Vec<u32> {
    match dxgi {
        87 | 90 | 91 => vec![87, 90, 91],
        88 | 92 | 93 => vec![88, 92, 93],
        _ => family(dxgi).collect(),
    }
}

/// Whether a view D3D12 allows on a resource of `dxgi` created as `base` can be in a Metal format
/// other than `base` up to sRGB (so the texture needs PFV). Fully typed colour resources are viewed
/// only in their own format; TYPELESS ones and depth formats in any member of their family.
pub fn family_views_differ(dxgi: u32, base: F) -> bool {
    let members = if is_typeless(dxgi) || is_depth(base) { family_members(dxgi) } else { vec![dxgi] };
    members.into_iter().any(|m| view_format(base, m).is_some_and(|f| f != base && !srgb_only(f, base)))
}

/// Whether a texture created in `base` from DXGI format `dxgi` with M4DX_TEXTURE_* `flags` needs
/// MTLTextureUsagePixelFormatView (always with M4DX_TEX_USAGE_NARROW=0).
pub fn needs_format_view(dxgi: u32, base: F, flags: u32) -> bool {
    use crate::wire::{M4DX_TEXTURE_DEPTH_STENCIL as DS, M4DX_TEXTURE_RENDER_TARGET as RT, M4DX_TEXTURE_UNORDERED as UAV};
    let level = tex_usage_narrow();
    let (rt, ds, uav) = (flags & RT != 0, flags & DS != 0, flags & UAV != 0);
    if level == 0 || !(rt || ds || uav) {
        return true;
    }
    if uav && (level < 2 || (rt && level < 3) || dxgi == 67) {
        return true;
    }
    if is_typeless(dxgi) && (level < 2 || is_depth(base)) && !(level == 1 && !uav && !is_depth(base) && narrow_srgb()) {
        return true;
    }
    family_views_differ(dxgi, base)
}

/// M4DX_TEX_NARROW_SRGB (default on since 2026-12-11, `=0` turns it off; needs M4DX_TEX_USAGE_NARROW level 1, the default): level 1 also
/// leaves PixelFormatView off TYPELESS colour render targets without UNORDERED_ACCESS whose family
/// members differ only by sRGB encoding (B8G8R8A8/X8 and BC1/2/3/7 families: `family_views_differ`
/// is false for them). Metal allows a linear<->sRGB view without PFV, so these keep lossless
/// compression. Unreal Engine 4 creates most of its 8-bit colour targets B8G8R8A8_TYPELESS
/// (Hellblade: 38, 4 of them in the G-buffer). Level 2 includes this; this flag takes only this
/// part of it (no UAV-only textures, no staged UAV clears).
pub fn narrow_srgb() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("M4DX_TEX_NARROW_SRGB").map_or(true, |v| v.trim() != "0"))
}

/// The same format up to sRGB encoding: a view Metal allows without MTLTextureUsagePixelFormatView.
pub fn srgb_only(a: F, b: F) -> bool {
    let lin = |f: F| match f {
        F::RGBA8Unorm_sRGB => F::RGBA8Unorm,
        F::BGRA8Unorm_sRGB => F::BGRA8Unorm,
        F::BC1_RGBA_sRGB => F::BC1_RGBA,
        F::BC2_RGBA_sRGB => F::BC2_RGBA,
        F::BC3_RGBA_sRGB => F::BC3_RGBA,
        F::BC7_RGBAUnorm_sRGB => F::BC7_RGBAUnorm,
        f => f,
    };
    lin(a) == lin(b)
}

/// The BC block encoding of a format (0: not block compressed). A texture view can't change it: D3D12 doesn't allow
/// that either, and Metal ends the process on it.
pub fn block_encoding(f: F) -> u8 {
    match f {
        F::BC1_RGBA | F::BC1_RGBA_sRGB => 1,
        F::BC2_RGBA | F::BC2_RGBA_sRGB => 2,
        F::BC3_RGBA | F::BC3_RGBA_sRGB => 3,
        F::BC4_RUnorm | F::BC4_RSnorm => 4,
        F::BC5_RGUnorm | F::BC5_RGSnorm => 5,
        F::BC6H_RGBUfloat | F::BC6H_RGBFloat => 6,
        F::BC7_RGBAUnorm | F::BC7_RGBAUnorm_sRGB => 7,
        _ => 0,
    }
}

/// CAMetalLayer only accepts a few formats; pick the drawable format for a DXGI back buffer format.
pub fn drawable_format(dxgi: u32) -> F {
    match dxgi {
        10 => F::RGBA16Float,
        24 => F::RGB10A2Unorm,
        29 | 91 => F::BGRA8Unorm_sRGB,
        _ => F::BGRA8Unorm,
    }
}

/// Bytes per element for the formats usable in texture buffers.
pub fn bytes_per_element(f: F) -> Option<u32> {
    Some(match f {
        F::RGBA32Float | F::RGBA32Uint | F::RGBA32Sint => 16,
        F::RGBA16Float | F::RGBA16Unorm | F::RGBA16Uint | F::RGBA16Snorm | F::RGBA16Sint | F::RG32Float | F::RG32Uint | F::RG32Sint => 8,
        F::RGB10A2Unorm | F::RGB10A2Uint | F::RG11B10Float | F::RGBA8Unorm | F::RGBA8Unorm_sRGB | F::RGBA8Uint | F::RGBA8Snorm
        | F::RGBA8Sint | F::RG16Float | F::RG16Unorm | F::RG16Uint | F::RG16Snorm | F::RG16Sint | F::R32Float | F::R32Uint
        | F::R32Sint | F::BGRA8Unorm | F::BGRA8Unorm_sRGB | F::RGB9E5Float => 4,
        F::RG8Unorm | F::RG8Uint | F::RG8Snorm | F::RG8Sint | F::R16Float | F::R16Unorm | F::R16Uint | F::R16Snorm | F::R16Sint
        | F::B5G6R5Unorm | F::BGR5A1Unorm | F::ABGR4Unorm => 2,
        F::R8Unorm | F::R8Uint | F::R8Snorm | F::R8Sint | F::A8Unorm => 1,
        _ => return None,
    })
}

/// (block width in pixels, bytes per block) for block-compressed formats.
pub fn block_info(f: F) -> Option<(u32, u32)> {
    Some(match f {
        F::BC1_RGBA | F::BC1_RGBA_sRGB | F::BC4_RUnorm | F::BC4_RSnorm => (4, 8),
        F::BC2_RGBA | F::BC2_RGBA_sRGB | F::BC3_RGBA | F::BC3_RGBA_sRGB | F::BC5_RGUnorm | F::BC5_RGSnorm | F::BC6H_RGBUfloat
        | F::BC6H_RGBFloat | F::BC7_RGBAUnorm | F::BC7_RGBAUnorm_sRGB => (4, 16),
        _ => return None,
    })
}

/// 'u' for unsigned-integer formats, 'i' for signed-integer ones, 'f' otherwise.
/// A D3D12 clear colour converted the way D3D12 converts it to `f` (Metal converts clear colours
/// differently: it wraps integers and overflows small floats to infinity): integer channels drop NaN
/// to 0, truncate and saturate to the channel's range; float16 and the packed unsigned floats clamp
/// finite values to their largest finite value (packed ones also drop negatives); UNORM/SNORM drop NaN.
pub fn clear_color(f: F, rgba: [f32; 4]) -> [f64; 4] {
    let bits: Option<[u32; 4]> = match f {
        F::R8Uint | F::RG8Uint | F::RGBA8Uint | F::R8Sint | F::RG8Sint | F::RGBA8Sint => Some([8; 4]),
        F::R16Uint | F::RG16Uint | F::RGBA16Uint | F::R16Sint | F::RG16Sint | F::RGBA16Sint => Some([16; 4]),
        F::R32Uint | F::RG32Uint | F::RGBA32Uint | F::R32Sint | F::RG32Sint | F::RGBA32Sint => Some([32; 4]),
        F::RGB10A2Uint => Some([10, 10, 10, 2]),
        _ => None,
    };
    let mut out = [0f64; 4];
    for (i, &v) in rgba.iter().enumerate() {
        let v = v as f64;
        out[i] = match (component_kind(f), bits) {
            ('u', Some(b)) => if v.is_nan() { 0.0 } else { v.trunc().clamp(0.0, ((1u64 << b[i]) - 1) as f64) },
            ('i', Some(b)) => {
                let half = (1u64 << (b[i] - 1)) as f64;
                if v.is_nan() { 0.0 } else { v.trunc().clamp(-half, half - 1.0) }
            }
            _ => match f {
                F::R16Float | F::RG16Float | F::RGBA16Float if v.is_finite() => v.clamp(-65504.0, 65504.0),
                F::RG11B10Float => {
                    let max = if i == 2 { 64512.0 } else { 65024.0 };
                    if v.is_nan() { v } else if v.is_finite() { v.clamp(0.0, max) } else if v > 0.0 { v } else { 0.0 }
                }
                F::RGB9E5Float => if v.is_nan() { 0.0 } else { v.clamp(0.0, 65408.0) },
                _ if v.is_nan() && !is_float_format(f) => 0.0,
                _ => v,
            },
        };
    }
    out
}

/// Formats whose channels are floating point (NaN survives a clear).
fn is_float_format(f: F) -> bool {
    matches!(f, F::R16Float | F::RG16Float | F::RGBA16Float | F::R32Float | F::RG32Float | F::RGBA32Float | F::RG11B10Float | F::RGB9E5Float)
}

pub fn component_kind(f: F) -> char {
    match f {
        F::R8Uint | F::R16Uint | F::R32Uint | F::RG8Uint | F::RG16Uint | F::RG32Uint | F::RGBA8Uint | F::RGB10A2Uint | F::RGBA16Uint
        | F::RGBA32Uint => 'u',
        F::R8Sint | F::R16Sint | F::R32Sint | F::RG8Sint | F::RG16Sint | F::RG32Sint | F::RGBA8Sint | F::RGBA16Sint | F::RGBA32Sint => 'i',
        _ => 'f',
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views_keep_the_block_encoding() {
        let same = |base, dxgi| block_encoding(view_format(base, dxgi).unwrap()) == block_encoding(base);
        // sRGB and signed members of one family; colour formats among themselves.
        assert!(same(F::BC1_RGBA_sRGB, 71) && same(F::BC7_RGBAUnorm, 99) && same(F::BC4_RUnorm, 81) && same(F::RGBA8Unorm, 42));
        // HZD under CPU load: a BC7 view of a BC1 texture; also block compressed against plain.
        assert!(!same(F::BC1_RGBA_sRGB, 99) && !same(F::RGBA8Unorm, 98) && !same(F::BC1_RGBA, 28));
    }

    #[test]
    fn srv_mappings() {
        let map = |c: [u32; 4]| 0x1000 | c[0] | c[1] << 3 | c[2] << 6 | c[3] << 9;
        // Other formats keep the app's mapping (0 = default).
        assert_eq!((srv_mapping(87, 0, false), srv_mapping(28, map([2, 1, 0, 3]), false)), (0, map([2, 1, 0, 3])));
        // B8G8R8X8: alpha reads 1, wherever the app routes it.
        assert_eq!(srv_mapping(88, 0, false), map([0, 1, 2, 5]));
        assert_eq!(srv_mapping(93, map([3, 3, 4, 0]), true), map([5, 5, 4, 0]));
        // B4G4R4A4 in Metal's ABGR4.
        assert_eq!(srv_mapping(115, 0, false), map([1, 2, 3, 0]));
        assert_eq!(srv_mapping(115, map([2, 1, 0, 5]), false), map([3, 2, 1, 5]));
        assert_eq!(srv_mapping(115, 0, true), 0);
    }

    #[test]
    fn family_views() {
        // Fully typed colour: only its own format.
        assert!(!family_views_differ(10, F::RGBA16Float));
        assert!(!family_views_differ(29, F::RGBA8Unorm_sRGB));
        assert!(!family_views_differ(26, F::RG11B10Float));
        // TYPELESS: the whole family; sRGB-only families need no PFV.
        assert!(family_views_differ(9, F::RGBA16Float));
        assert!(family_views_differ(27, F::RGBA8Unorm));
        assert!(!family_views_differ(90, F::BGRA8Unorm));
        assert!(!family_views_differ(92, F::BGRA8Unorm));
        assert!(!family_views_differ(97, F::BC7_RGBAUnorm));
        assert!(family_views_differ(79, F::BC4_RUnorm));
        // Depth: colour views read depth; stencil views need PFV.
        assert!(!family_views_differ(40, F::Depth32Float));
        assert!(!family_views_differ(55, F::Depth16Unorm));
        assert!(family_views_differ(45, F::Depth32Float_Stencil8));
        assert!(family_views_differ(20, F::Depth32Float_Stencil8));
        assert!(!family_views_differ(39, F::Depth32Float));
    }
}
