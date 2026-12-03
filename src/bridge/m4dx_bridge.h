/* SPDX-License-Identifier: LGPL-2.1-or-later */
/* PE-side API of m4dxbridge.dll, used by d3d12.dll and dxgi.dll. */
#ifndef M4DX_BRIDGE_H
#define M4DX_BRIDGE_H

#include <windef.h>
#include "m4dx/unixcalls.h"

#ifdef M4DX_BRIDGE_BUILD
#define M4DX_BRIDGE_API __declspec(dllexport)
#else
#define M4DX_BRIDGE_API __declspec(dllimport)
#endif

#ifdef __cplusplus
extern "C" {
#endif

/* Calls the unix side. `code` is an enum m4dx_unix_call; returns an NTSTATUS. */
M4DX_BRIDGE_API LONG WINAPI m4dx_unix_call(UINT code, void *params);

#ifdef __cplusplus
}
#endif

#endif /* M4DX_BRIDGE_H */
