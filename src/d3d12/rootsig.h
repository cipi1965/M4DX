/* SPDX-License-Identifier: LGPL-2.1-or-later */
/*
 * D3D12 root signatures: the RTS0 binary format (serialize / deserialize) and an owning,
 * version-normalised representation.
 *
 * Format reference: the D3D12 root signature serialization used by D3D12SerializeRootSignature,
 * D3D12SerializeVersionedRootSignature and DXC (`-T rootsig_1_x`, or the RTS0 part embedded in
 * a shader container). Layout as documented in vkd3d-shader (LGPL-2.1-or-later) and the
 * DirectX specs; this is an independent implementation.
 */
#pragma once

#include <windows.h>
#include <d3d12.h>
#include <cstdint>
#include <vector>

namespace m4dx {

/* Root signature 1.2 (static sampler flags). The mingw-w64 headers don't define it yet; the layout
 * matches the Agility SDK's D3D12_STATIC_SAMPLER_DESC1 / D3D12_ROOT_SIGNATURE_DESC2, and Desc_1_2
 * shares the union slot of D3D12_VERSIONED_ROOT_SIGNATURE_DESC with Desc_1_1. */
constexpr D3D_ROOT_SIGNATURE_VERSION kRootSignatureVersion12 = (D3D_ROOT_SIGNATURE_VERSION)3;
struct StaticSamplerDesc1 {
    D3D12_STATIC_SAMPLER_DESC desc;
    UINT Flags; /* D3D12_SAMPLER_FLAGS */
};
struct RootSignatureDesc2 {
    UINT NumParameters;
    const D3D12_ROOT_PARAMETER1 *pParameters;
    UINT NumStaticSamplers;
    const StaticSamplerDesc1 *pStaticSamplers;
    D3D12_ROOT_SIGNATURE_FLAGS Flags;
};
static_assert(sizeof(StaticSamplerDesc1) == 56, "D3D12_STATIC_SAMPLER_DESC1 layout");
static_assert(sizeof(RootSignatureDesc2) == sizeof(D3D12_ROOT_SIGNATURE_DESC1), "D3D12_ROOT_SIGNATURE_DESC2 layout");
inline const RootSignatureDesc2 &desc_1_2(const D3D12_VERSIONED_ROOT_SIGNATURE_DESC &d)
{
    return *reinterpret_cast<const RootSignatureDesc2 *>(&d.Desc_1_1);
}

/* Owning copy of a root signature, always stored in the 1.1 shape (1.0 is converted with the
 * documented 1.0 default flags; 1.2 static-sampler flags are kept separately). */
struct RootSignatureData {
    D3D_ROOT_SIGNATURE_VERSION version = D3D_ROOT_SIGNATURE_VERSION_1_1; /* version it was serialized as */
    D3D12_ROOT_SIGNATURE_FLAGS flags = D3D12_ROOT_SIGNATURE_FLAG_NONE;
    std::vector<D3D12_ROOT_PARAMETER1> params;           /* tables point into `ranges` */
    std::vector<std::vector<D3D12_DESCRIPTOR_RANGE1>> ranges; /* one vector per parameter */
    std::vector<D3D12_STATIC_SAMPLER_DESC> samplers;
    std::vector<UINT> sampler_flags;                     /* 1.2 D3D12_SAMPLER_FLAGS, 0 otherwise */

    /* Fixes the table pointers in `params` after copying or resizing. */
    void relink();
};

/* Parses raw RTS0 data or a DXBC container with an RTS0 part. Returns false on malformed data. */
bool parse_root_signature(const void *data, size_t size, RootSignatureData &out);

/* Serializes to a DXBC container with one RTS0 part, in the given version. */
bool serialize_root_signature(const D3D12_VERSIONED_ROOT_SIGNATURE_DESC &desc, std::vector<uint8_t> &out);

/* Finds a part (e.g. 'RTS0', 'DXIL') in a DXBC container. */
bool find_dxbc_part(const void *data, size_t size, uint32_t fourcc, const uint8_t **part, size_t *part_size);

constexpr uint32_t fourcc(char a, char b, char c, char d)
{
    return (uint32_t)(uint8_t)a | ((uint32_t)(uint8_t)b << 8) | ((uint32_t)(uint8_t)c << 16) | ((uint32_t)(uint8_t)d << 24);
}

} // namespace m4dx
