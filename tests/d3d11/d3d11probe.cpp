/* SPDX-License-Identifier: LGPL-3.0-or-later */
/* d3d11probe: M4DX's d3d11.dll stub must fail D3D11CreateDevice cleanly (no device, no crash). */
#include <windows.h>
#include <d3d11.h>
#include <cstdio>

typedef HRESULT(WINAPI *PFN_create)(IDXGIAdapter *, D3D_DRIVER_TYPE, HMODULE, UINT, const D3D_FEATURE_LEVEL *, UINT, UINT, ID3D11Device **,
                                    D3D_FEATURE_LEVEL *, ID3D11DeviceContext **);

int main()
{
    HMODULE m = LoadLibraryA("d3d11.dll");
    if (!m) { printf("FAIL: d3d11.dll didn't load\n"); return 1; }
    auto create = (PFN_create)(void *)GetProcAddress(m, "D3D11CreateDevice");
    if (!create) { printf("FAIL: no D3D11CreateDevice\n"); return 1; }
    ID3D11Device *dev = (ID3D11Device *)1;
    ID3D11DeviceContext *ctx = (ID3D11DeviceContext *)1;
    D3D_FEATURE_LEVEL fl = D3D_FEATURE_LEVEL_11_0;
    HRESULT hr = create(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr, 0, nullptr, 0, D3D11_SDK_VERSION, &dev, &fl, &ctx);
    if (hr != DXGI_ERROR_UNSUPPORTED || dev || ctx || fl != 0) {
        printf("FAIL: D3D11CreateDevice hr=%08lx dev=%p ctx=%p fl=%x (want DXGI_ERROR_UNSUPPORTED and nulls)\n", (unsigned long)hr, (void *)dev,
               (void *)ctx, (unsigned)fl);
        return 1;
    }
    /* Support check form (no outputs) must fail the same way. */
    hr = create(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr, 0, nullptr, 0, D3D11_SDK_VERSION, nullptr, nullptr, nullptr);
    if (hr != DXGI_ERROR_UNSUPPORTED) { printf("FAIL: check-only call hr=%08lx\n", (unsigned long)hr); return 1; }
    printf("PASS: d3d11 stub reports no device\n");
    return 0;
}
