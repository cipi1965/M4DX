/* SPDX-License-Identifier: LGPL-2.1-or-later */
/* bridgeprobe.exe: loads m4dxbridge.dll and asks the unix side about the Metal device. */
#include <windows.h>
#include <stdio.h>
#include "m4dx_bridge.h"

int main(void)
{
    struct m4dx_probe_params p = { .wire_version = M4DX_WIRE_VERSION };
    LONG status = m4dx_unix_call(M4DX_CALL_PROBE, &p);
    if (status != 0) {
        printf("FAIL: probe returned NTSTATUS 0x%08lx\n", (unsigned long)status);
        return 1;
    }
    printf("unix wire v%u, arch=%s, device=\"%s\", metal4=%u\n", p.unix_wire_version,
           p.unix_arch == 1 ? "x86_64" : p.unix_arch == 2 ? "aarch64" : "?", p.device_name, p.metal4);
    return p.unix_wire_version == M4DX_WIRE_VERSION && p.metal4 ? 0 : 2;
}
