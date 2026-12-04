/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * d3d11.dll: a stub that reports "no D3D11 device". M4DX implements D3D12 only. Engines that probe
 * D3D11 at startup (UE4's D3D11 RHI and Streamline pre-init, for example) would otherwise load
 * CrossOver's builtin d3d11.dll, which is D3DMetal's: its shared init then runs next to our DXGI and
 * crashes (Returnal, 2026-12-04). Every entry point fails cleanly with null outputs instead, so the
 * caller moves on to D3D12. A real D3D11 is planned separately: research/d3d11_plan.md.
 */
#include <windows.h>
#include <d3d11.h>

#include "com.h"

namespace {

void note(const char *fn)
{
    static LONG logged;
    if (InterlockedExchange(&logged, 1) == 0) {
        M4DX_LOG("d3d11: %s: D3D11 isn't supported (M4DX is D3D12-only), returning DXGI_ERROR_UNSUPPORTED", fn);
    }
}

template <typename T> void clear(T **p)
{
    if (p) *p = nullptr;
}

} // namespace

extern "C" HRESULT WINAPI D3D11CreateDevice(IDXGIAdapter *, D3D_DRIVER_TYPE, HMODULE, UINT, const D3D_FEATURE_LEVEL *, UINT, UINT,
                                            ID3D11Device **device, D3D_FEATURE_LEVEL *level, ID3D11DeviceContext **context)
{
    note("D3D11CreateDevice");
    clear(device);
    clear(context);
    if (level) *level = (D3D_FEATURE_LEVEL)0;
    return DXGI_ERROR_UNSUPPORTED;
}

extern "C" HRESULT WINAPI D3D11CreateDeviceAndSwapChain(IDXGIAdapter *, D3D_DRIVER_TYPE, HMODULE, UINT, const D3D_FEATURE_LEVEL *, UINT, UINT,
                                                        const DXGI_SWAP_CHAIN_DESC *, IDXGISwapChain **swapchain, ID3D11Device **device,
                                                        D3D_FEATURE_LEVEL *level, ID3D11DeviceContext **context)
{
    note("D3D11CreateDeviceAndSwapChain");
    clear(swapchain);
    clear(device);
    clear(context);
    if (level) *level = (D3D_FEATURE_LEVEL)0;
    return DXGI_ERROR_UNSUPPORTED;
}

extern "C" HRESULT WINAPI D3D11On12CreateDevice(IUnknown *, UINT, const D3D_FEATURE_LEVEL *, UINT, IUnknown *const *, UINT, UINT,
                                                ID3D11Device **device, ID3D11DeviceContext **context, D3D_FEATURE_LEVEL *level)
{
    note("D3D11On12CreateDevice");
    clear(device);
    clear(context);
    if (level) *level = (D3D_FEATURE_LEVEL)0;
    return DXGI_ERROR_UNSUPPORTED;
}

extern "C" HRESULT WINAPI D3D11CoreCreateDevice(IDXGIFactory *, IDXGIAdapter *, UINT, const D3D_FEATURE_LEVEL *, UINT, ID3D11Device **device)
{
    note("D3D11CoreCreateDevice");
    clear(device);
    return DXGI_ERROR_UNSUPPORTED;
}

/* WinRT interop (Windows.Graphics.DirectX.Direct3D11): no D3D11 device to wrap. */
extern "C" HRESULT WINAPI CreateDirect3D11DeviceFromDXGIDevice(IUnknown *, IUnknown **out)
{
    note("CreateDirect3D11DeviceFromDXGIDevice");
    clear(out);
    return E_NOTIMPL;
}

extern "C" HRESULT WINAPI CreateDirect3D11SurfaceFromDXGISurface(IUnknown *, IUnknown **out)
{
    note("CreateDirect3D11SurfaceFromDXGISurface");
    clear(out);
    return E_NOTIMPL;
}
