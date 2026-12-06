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

fn f16_bits_to_f32(h: u32) -> f32 {
    let (sign, e, m) = ((h >> 15) & 1, (h >> 10) & 31, h & 1023);
    let mag = match (e, m) {
        (0, _) => m as f32 * 2f32.powi(-24),
        (31, 0) => f32::INFINITY,
        (31, _) => f32::from_bits(0x7f80_0000 | (m << 13)), // NaN, payload kept in the top mantissa bits
        _ => f32::from_bits(((e + 112) << 23) | (m << 13)),
    };
    if sign != 0 { -mag } else { mag }
}

/// An unsigned float with `mbits` mantissa bits and a 5-bit exponent (R11G11B10's channels).
fn small_float_bits(bits: u32, mbits: u32) -> f32 {
    let (e, m) = (bits >> mbits, bits & ((1 << mbits) - 1));
    match e {
        0 => m as f32 / (1 << mbits) as f32 * 2f32.powi(-14),
        31 if m == 0 => f32::INFINITY,
        31 => f32::NAN,
        _ => (1.0 + m as f32 / (1 << mbits) as f32) * 2f32.powi(e as i32 - 15),
    }
}

/// The float channels of one packed texel of a float format (values: the texel's bytes in memory
/// order, as 32-bit words), for formats whose UAV uint clears otherwise go through an integer view.
pub fn decode_float_texel(f: F, values: &[u32; 4]) -> Option<[f32; 4]> {
    let w = values[0];
    Some(match f {
        F::R16Float => [f16_bits_to_f32(w & 0xffff), 0.0, 0.0, 1.0],
        F::RG16Float => [f16_bits_to_f32(w & 0xffff), f16_bits_to_f32(w >> 16), 0.0, 1.0],
        F::RGBA16Float => [f16_bits_to_f32(w & 0xffff), f16_bits_to_f32(w >> 16), f16_bits_to_f32(values[1] & 0xffff), f16_bits_to_f32(values[1] >> 16)],
        F::RG11B10Float => [small_float_bits(w & 0x7ff, 6), small_float_bits((w >> 11) & 0x7ff, 6), small_float_bits(w >> 22, 5), 1.0],
        F::RGB9E5Float => {
            let e = (w >> 27) as i32 - 15 - 9;
            let c = |m: u32| m as f32 * 2f32.powi(e);
            [c(w & 0x1ff), c((w >> 9) & 0x1ff), c((w >> 18) & 0x1ff), 1.0]
        }
        _ => return None,
    })
}

/// DXGI TYPELESS formats (views may reinterpret them in any member of the family).
pub fn is_typeless(dxgi: u32) -> bool {
    matches!(dxgi, 1 | 5 | 9 | 15 | 19 | 21 | 22 | 23 | 27 | 33 | 39 | 44 | 46 | 47 | 48 | 53 | 60 | 70 | 73 | 76 | 79 | 82 | 90 | 92 | 94 | 97)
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
