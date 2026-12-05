/* SPDX-License-Identifier: LGPL-3.0-or-later */
/* adaptertest [VENDOR DEVICE UMD_HIGH UMD_LOW]: prints the first DXGI adapter's identity and checks it.
 * With no arguments the adapter must be M4DX's own (Apple vendor, no driver version from CheckInterfaceSupport).
 * With arguments (hex), it must report that vendor, device and user-mode driver version (the M4DX_GPU spoof). */
#define COBJMACROS
#include <windows.h>
#include <dxgi1_6.h>
#include <stdio.h>
#include <stdlib.h>

int main(int argc, char **argv)
{
    IDXGIFactory1 *f = NULL;
    IDXGIAdapter1 *a = NULL;
    DXGI_ADAPTER_DESC1 d;
    LARGE_INTEGER umd = {0};
    HRESULT hr;
    if (FAILED(CreateDXGIFactory1(&IID_IDXGIFactory1, (void **)&f)) || FAILED(IDXGIFactory1_EnumAdapters1(f, 0, &a))) {
        printf("FAIL: no adapter\n");
        return 1;
    }
    IDXGIAdapter1_GetDesc1(a, &d);
    hr = IDXGIAdapter1_CheckInterfaceSupport(a, &IID_IDXGIDevice, &umd);
    printf("adapter \"%ls\" vendor %#x device %#x, CheckInterfaceSupport %#lx umd %08lx.%08lx\n", d.Description, d.VendorId,
           d.DeviceId, (unsigned long)hr, (unsigned long)umd.HighPart, (unsigned long)umd.LowPart);
    int ok;
    if (argc < 5) {
        ok = d.VendorId == 0x106b && hr == DXGI_ERROR_UNSUPPORTED;
    } else {
        ok = d.VendorId == strtoul(argv[1], NULL, 16) && d.DeviceId == strtoul(argv[2], NULL, 16) && hr == S_OK &&
             (unsigned long)umd.HighPart == strtoul(argv[3], NULL, 16) && (unsigned long)umd.LowPart == strtoul(argv[4], NULL, 16);
    }
    printf("%s\n", ok ? "PASS" : "FAIL");
    IDXGIAdapter1_Release(a);
    IDXGIFactory1_Release(f);
    return ok ? 0 : 1;
}
