/* SPDX-License-Identifier: LGPL-3.0-or-later */
/* bridgeprobe.exe: loads m4dxbridge.dll and asks the unix side about the Metal device. */
#include <windows.h>
#include <stdio.h>
#include "m4dx_bridge.h"
#include "m4dx/build_id.h"

int main(void)
{
    struct m4dx_probe_params p = { .wire_version = M4DX_WIRE_VERSION, .pe_build_id = M4DX_BUILD_ID };
    GetModuleFileNameA(NULL, p.pe_path, sizeof(p.pe_path) - 1);
    LONG status = m4dx_unix_call(M4DX_CALL_PROBE, &p);
    if (status != 0) {
        printf("FAIL: probe returned NTSTATUS 0x%08lx\n", (unsigned long)status);
        return 1;
    }
    printf("unix wire v%u, arch=%s, device=\"%s\", metal4=%u, pe %s unix %s%s\n", p.unix_wire_version,
           p.unix_arch == 1 ? "x86_64" : p.unix_arch == 2 ? "aarch64" : "?", p.device_name, p.metal4, M4DX_BUILD_ID,
           p.unix_build_id, p.mixed ? " (MIXED)" : "");
    return p.unix_wire_version == M4DX_WIRE_VERSION && p.metal4 ? 0 : 2;
}
