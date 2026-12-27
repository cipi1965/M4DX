/* SPDX-License-Identifier: LGPL-3.0-or-later */
/* Private interfaces between M4DX's own DLLs (d3d12.dll <-> dxgi.dll, tests). */
#pragma once

#include <unknwn.h>
#include <d3d12.h>
#include <cstdint>

/* Any M4DX object backed by a unix-side handle. */
MIDL_INTERFACE("6d34e4a1-3c0f-4a7e-9a39-2f1b7f0c4d01")
IM4DXUnixObject : public IUnknown {
    virtual uint64_t STDMETHODCALLTYPE UnixHandle() = 0;
};
__CRT_UUID_DECL(IM4DXUnixObject, 0x6d34e4a1, 0x3c0f, 0x4a7e, 0x9a, 0x39, 0x2f, 0x1b, 0x7f, 0x0c, 0x4d, 0x01)

/* d3d12.dll device services used by dxgi.dll. */
MIDL_INTERFACE("6d34e4a1-3c0f-4a7e-9a39-2f1b7f0c4d02")
IM4DXDevice : public IUnknown {
    /* Wraps a unix texture handle (takes ownership) into an ID3D12Resource. */
    virtual HRESULT STDMETHODCALLTYPE WrapTexture(uint64_t texture, const D3D12_RESOURCE_DESC *desc, ID3D12Resource **out) = 0;
};
__CRT_UUID_DECL(IM4DXDevice, 0x6d34e4a1, 0x3c0f, 0x4a7e, 0x9a, 0x39, 0x2f, 0x1b, 0x7f, 0x0c, 0x4d, 0x02)

/* d3d12.dll command lists, for M4DX's nvngx.dll (DLSS -> Metal temporal scaler): appends a wire record the PE side
 * doesn't record itself. Only M4DX_OP_UPSCALE is accepted. */
MIDL_INTERFACE("6d34e4a1-3c0f-4a7e-9a39-2f1b7f0c4d03")
IM4DXCommandListExt : public IUnknown {
    virtual HRESULT STDMETHODCALLTYPE AppendRecord(uint16_t op, const void *rec, uint32_t size) = 0;
};
/* d3d12.dll's device, for M4DX's nvngx.dll: the app released a DLSS feature. An interface of its own, so that a d3d12.dll without it says so. */
MIDL_INTERFACE("6d34e4a1-3c0f-4a7e-9a39-2f1b7f0c4d04")
IM4DXUpscaleDevice : public IUnknown {
    virtual HRESULT STDMETHODCALLTYPE ReleaseUpscale(uint64_t feature) = 0;
};
__CRT_UUID_DECL(IM4DXUpscaleDevice, 0x6d34e4a1, 0x3c0f, 0x4a7e, 0x9a, 0x39, 0x2f, 0x1b, 0x7f, 0x0c, 0x4d, 0x04)
__CRT_UUID_DECL(IM4DXCommandListExt, 0x6d34e4a1, 0x3c0f, 0x4a7e, 0x9a, 0x39, 0x2f, 0x1b, 0x7f, 0x0c, 0x4d, 0x03)
