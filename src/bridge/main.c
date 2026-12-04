/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * m4dxbridge.dll: the only M4DX PE module that talks to the unix side.
 * It is a Wine *builtin* DLL (post-processed with `winebuild --builtin`), which is
 * what allows it to own a unix library (m4dxbridge.so) through Wine's unixlib API.
 */
#define M4DX_BRIDGE_BUILD
#include <windef.h>
#include <winbase.h>
#include "m4dx_bridge.h"

/* From Wine's winecrt0 (static) and ntdll; see wine/unixlib.h. */
typedef UINT64 unixlib_handle_t;
extern unixlib_handle_t __wine_unixlib_handle;
extern LONG (WINAPI *__wine_unix_call_dispatcher)(unixlib_handle_t, unsigned int, void *);
extern LONG WINAPI __wine_init_unix_call(void);

BOOL WINAPI DllMain(HINSTANCE instance, DWORD reason, LPVOID reserved)
{
    (void)reserved;
    if (reason != DLL_PROCESS_ATTACH)
        return TRUE;
    DisableThreadLibraryCalls(instance);
    /* Loads m4dxbridge.so from the matching *-unix directory; fails if it is missing. */
    return __wine_init_unix_call() == 0;
}

LONG WINAPI m4dx_unix_call(UINT code, void *params)
{
    return __wine_unix_call_dispatcher(__wine_unixlib_handle, code, params);
}
