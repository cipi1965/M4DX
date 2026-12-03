// SPDX-License-Identifier: LGPL-2.1-or-later
//! DXGI_FORMAT -> MTLPixelFormat.
use objc2_metal::MTLPixelFormat;

pub fn mtl_format(dxgi: u32) -> Option<MTLPixelFormat> {
    Some(match dxgi {
        2 => MTLPixelFormat::RGBA32Float,         // R32G32B32A32_FLOAT
        10 => MTLPixelFormat::RGBA16Float,        // R16G16B16A16_FLOAT
        24 => MTLPixelFormat::RGB10A2Unorm,       // R10G10B10A2_UNORM
        26 => MTLPixelFormat::RG11B10Float,       // R11G11B10_FLOAT
        28 => MTLPixelFormat::RGBA8Unorm,         // R8G8B8A8_UNORM
        29 => MTLPixelFormat::RGBA8Unorm_sRGB,    // R8G8B8A8_UNORM_SRGB
        40 => MTLPixelFormat::Depth32Float,       // D32_FLOAT
        45 => MTLPixelFormat::Depth32Float_Stencil8, // D24_UNORM_S8_UINT: no D24S8 on Apple GPUs
        87 => MTLPixelFormat::BGRA8Unorm,         // B8G8R8A8_UNORM
        91 => MTLPixelFormat::BGRA8Unorm_sRGB,    // B8G8R8A8_UNORM_SRGB
        _ => return None,
    })
}

/// CAMetalLayer only accepts a few formats; pick the drawable format for a DXGI back buffer format.
pub fn drawable_format(dxgi: u32) -> MTLPixelFormat {
    match dxgi {
        10 => MTLPixelFormat::RGBA16Float,
        24 => MTLPixelFormat::RGB10A2Unorm,
        29 | 91 => MTLPixelFormat::BGRA8Unorm_sRGB,
        _ => MTLPixelFormat::BGRA8Unorm,
    }
}
