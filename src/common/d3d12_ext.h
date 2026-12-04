/* SPDX-License-Identifier: LGPL-3.0-or-later */
/* D3D12 interfaces newer than the mingw-w64 headers M4DX builds with, declared the way those
 * headers declare theirs (tools/gen_stubs.py parses this file too). Methods, order and IIDs
 * follow Microsoft's d3d12.h (DirectX-Headers). */
#pragma once

#include <d3d12.h>

#ifndef D3D12_PIPELINE_STATE_FLAG_DYNAMIC_DEPTH_BIAS
#define D3D12_PIPELINE_STATE_FLAG_DYNAMIC_DEPTH_BIAS ((D3D12_PIPELINE_STATE_FLAGS)0x4)
#define D3D12_PIPELINE_STATE_FLAG_DYNAMIC_INDEX_BUFFER_STRIP_CUT ((D3D12_PIPELINE_STATE_FLAGS)0x8)
#endif

/* DEPTH_STENCIL2: per-face stencil masks (OPTIONS14.IndependentFrontAndBackStencilRefMaskSupported). */
#define M4DX_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL2 26
typedef struct M4DX_DEPTH_STENCILOP_DESC1 {
    D3D12_STENCIL_OP StencilFailOp;
    D3D12_STENCIL_OP StencilDepthFailOp;
    D3D12_STENCIL_OP StencilPassOp;
    D3D12_COMPARISON_FUNC StencilFunc;
    UINT8 StencilReadMask;
    UINT8 StencilWriteMask;
} M4DX_DEPTH_STENCILOP_DESC1;
typedef struct M4DX_DEPTH_STENCIL_DESC2 {
    WINBOOL DepthEnable;
    D3D12_DEPTH_WRITE_MASK DepthWriteMask;
    D3D12_COMPARISON_FUNC DepthFunc;
    WINBOOL StencilEnable;
    M4DX_DEPTH_STENCILOP_DESC1 FrontFace;
    M4DX_DEPTH_STENCILOP_DESC1 BackFace;
    WINBOOL DepthBoundsTestEnable;
} M4DX_DEPTH_STENCIL_DESC2;

#ifndef __ID3D12GraphicsCommandList8_INTERFACE_DEFINED__
#define __ID3D12GraphicsCommandList8_INTERFACE_DEFINED__
MIDL_INTERFACE("ee936ef9-599d-4d28-938e-23c4ad05ce51")
ID3D12GraphicsCommandList8 : public ID3D12GraphicsCommandList7
{
    virtual void STDMETHODCALLTYPE OMSetFrontAndBackStencilRef(
        UINT front_stencil_ref,
        UINT back_stencil_ref) = 0;

};
__CRT_UUID_DECL(ID3D12GraphicsCommandList8, 0xee936ef9, 0x599d, 0x4d28, 0x93,0x8e, 0x23,0xc4,0xad,0x05,0xce,0x51)
#endif

#ifndef __ID3D12GraphicsCommandList9_INTERFACE_DEFINED__
#define __ID3D12GraphicsCommandList9_INTERFACE_DEFINED__
MIDL_INTERFACE("34ed2808-ffe6-4c2b-b11a-cabd2b0c59e1")
ID3D12GraphicsCommandList9 : public ID3D12GraphicsCommandList8
{
    virtual void STDMETHODCALLTYPE RSSetDepthBias(
        FLOAT depth_bias,
        FLOAT depth_bias_clamp,
        FLOAT slope_scaled_depth_bias) = 0;

    virtual void STDMETHODCALLTYPE IASetIndexBufferStripCutValue(
        D3D12_INDEX_BUFFER_STRIP_CUT_VALUE ib_strip_cut_value) = 0;

};
__CRT_UUID_DECL(ID3D12GraphicsCommandList9, 0x34ed2808, 0xffe6, 0x4c2b, 0xb1,0x1a, 0xca,0xbd,0x2b,0x0c,0x59,0xe1)
#endif
