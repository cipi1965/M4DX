// SPDX-License-Identifier: LGPL-3.0-or-later
// Stereo 3D (M4DX_STEREO, research/stereo.md §1): make a full side-by-side monitor look one eye wide
// to the game, so that it renders at the eye's size and aspect.
//
// With M4DX_STEREO set, the game's imports of a few user32 functions are patched at load time
// (dxgi.dll is a static import of the games we target, so this runs before their first window):
// - the SBS monitor reports half its width (GetMonitorInfo, EnumDisplayMonitors, EnumDisplaySettings);
// - a top-level window the game puts on that monitor is really made twice as wide, while the game is
//   told its own size (SetWindowPos, CreateWindowEx, GetWindowRect/GetClientRect, window messages);
// - mouse positions in the right half are folded into the left one (both eyes show the same UI).
// M4DX's present then fills the whole window: the drawable is two eyes wide.
// Without M4DX_STEREO nothing is patched.
//
// Ported from sfstereo (src/sfstereo.c, "virtual monitor" and "user32 hooks"), Gioele Segnini's own
// project, used here with his permission.
#include <windows.h>
#include <psapi.h>
#include <cstdarg>
#include <cstdio>
#include <cstdlib>
#include <cstring>

#include "m4dx/unixcalls.h"

namespace {

bool g_set;                // M4DX_STEREO set (anything but empty or 0)
bool g_on;                 // and an SBS monitor found: the hooks are installed
int g_hooks;               // user32 imports patched
RECT g_mon;                // the SBS monitor (real coordinates)
int g_vw;                  // one eye's width
HMONITOR g_hmon;
WCHAR g_mondev[32];

void slog(const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    std::fputs("m4dx: stereo: ", stderr);
    std::vfprintf(stderr, fmt, ap);
    std::fputc('\n', stderr);
    va_end(ap);
}

// Minimum width/height of a full-SBS monitor, x10 (two 16:9 eyes = 35, two 16:10 = 32).
int min_aspect10()
{
    const char *v = std::getenv("M4DX_STEREO_MIN_ASPECT10");
    return v ? std::atoi(v) : 28;
}

// Set when M4DX_STEREO_MONITOR_X matched no monitor: any qualifying one is taken (the virtual SBS screen may come back
// at another x after a reconnect).
bool g_any_x;
char g_seen[256]; // monitors seen by the last search (log on failure)

BOOL CALLBACK find_mon(HMONITOR h, HDC, LPRECT r, LPARAM)
{
    int w = r->right - r->left, ht = r->bottom - r->top;
    size_t n = std::strlen(g_seen);
    if (n + 40 < sizeof g_seen)
        std::snprintf(g_seen + n, sizeof g_seen - n, " %dx%d@%ld,%ld", w, ht, r->left, r->top);
    const char *mx = g_any_x ? nullptr : std::getenv("M4DX_STEREO_MONITOR_X"); // pick by left edge when several qualify
    if (g_on || ht <= 0 || w * 10 < ht * min_aspect10() || (mx && r->left != std::atoi(mx)))
        return TRUE;
    MONITORINFOEXW mi = {};
    mi.cbSize = sizeof mi;
    GetMonitorInfoW(h, &mi);
    g_on = true;
    g_mon = *r;
    g_vw = w / 2;
    g_hmon = h;
    lstrcpynW(g_mondev, mi.szDevice, 32);
    return TRUE;
}

inline bool on_mon_r(int x) { return g_on && x >= g_mon.left && x < g_mon.right; }
inline bool on_mon_v(int x) { return g_on && x >= g_mon.left && x < g_mon.left + g_vw; }
// real -> virtual for edges (halved), real -> virtual for points (both eyes alias), virtual -> real
inline int r2v(int x) { return on_mon_r(x) || x == g_mon.right ? g_mon.left + (x - g_mon.left) / 2 : x; }
inline int r2vp(int x) { return on_mon_r(x) ? g_mon.left + (x - g_mon.left) % g_vw : x; }
inline int v2r(int x) { return on_mon_v(x) || x == g_mon.left + g_vw ? g_mon.left + (x - g_mon.left) * 2 : x; }

/* ---- windows made two eyes wide ---- */
constexpr int MAXW = 16;
HWND g_sw[MAXW];
WNDPROC g_swproc[MAXW];
int g_nsw;
int sw_idx(HWND h)
{
    for (int i = 0; i < g_nsw; i++)
        if (g_sw[i] == h) return i;
    return -1;
}
bool is_scaled(HWND h) { return sw_idx(h) >= 0; }

inline int xl(LPARAM l) { return (int)(short)LOWORD(l); }
inline int yl(LPARAM l) { return (int)(short)HIWORD(l); }

LRESULT CALLBACK sw_proc(HWND h, UINT m, WPARAM w, LPARAM l)
{
    int i = sw_idx(h);
    WNDPROC p = i >= 0 ? g_swproc[i] : DefWindowProcW;
    switch (m) {
    case WM_SIZE: l = MAKELPARAM(LOWORD(l) / 2, HIWORD(l)); break;
    case WM_MOVE: l = MAKELPARAM(r2v(xl(l)), yl(l)); break;
    case WM_MOUSEMOVE: case WM_LBUTTONDOWN: case WM_LBUTTONUP: case WM_LBUTTONDBLCLK: case WM_RBUTTONDOWN:
    case WM_RBUTTONUP: case WM_RBUTTONDBLCLK: case WM_MBUTTONDOWN: case WM_MBUTTONUP: case WM_MBUTTONDBLCLK:
    case WM_XBUTTONDOWN: case WM_XBUTTONUP: case WM_XBUTTONDBLCLK: case WM_MOUSEHOVER:
        l = MAKELPARAM(xl(l) % g_vw, yl(l)); // client coordinates: fold the right eye onto the left
        break;
    case WM_MOUSEWHEEL: case WM_MOUSEHWHEEL: case WM_NCHITTEST: case WM_NCMOUSEMOVE: case WM_NCLBUTTONDOWN:
    case WM_NCLBUTTONUP: case WM_CONTEXTMENU:
        l = MAKELPARAM(r2vp(xl(l)), yl(l)); // screen coordinates
        break;
    case WM_WINDOWPOSCHANGING: case WM_WINDOWPOSCHANGED: {
        auto *wp = (WINDOWPOS *)l;
        int rx = wp->x, rcx = wp->cx;
        if (!(wp->flags & SWP_NOMOVE)) wp->x = r2v(wp->x);
        if (!(wp->flags & SWP_NOSIZE)) wp->cx = wp->cx / 2;
        int vx = wp->x, vcx = wp->cx;
        LRESULT r = CallWindowProcW(p, h, m, w, l);
        if (!(wp->flags & SWP_NOMOVE)) wp->x = wp->x == vx ? rx : v2r(wp->x);
        if (!(wp->flags & SWP_NOSIZE)) wp->cx = wp->cx == vcx ? rcx : wp->cx * 2;
        return r;
    }
    case WM_NCCALCSIZE:
        if (w) {
            auto *nc = (NCCALCSIZE_PARAMS *)l;
            RECT o = nc->rgrc[0];
            nc->rgrc[0].left = r2v(o.left);
            nc->rgrc[0].right = r2v(o.right);
            LRESULT r = CallWindowProcW(p, h, m, w, l);
            nc->rgrc[0].left = v2r(nc->rgrc[0].left);
            nc->rgrc[0].right = v2r(nc->rgrc[0].right);
            return r;
        }
        break;
    case WM_GETMINMAXINFO: {
        LRESULT r = CallWindowProcW(p, h, m, w, l);
        auto *mm = (MINMAXINFO *)l;
        mm->ptMaxTrackSize.x = 32767;
        mm->ptMaxSize.x = 32767;
        return r;
    }
    }
    return CallWindowProcW(p, h, m, w, l);
}

void sw_add(HWND h)
{
    if (!h || sw_idx(h) >= 0 || g_nsw >= MAXW) return;
    g_sw[g_nsw] = h;
    g_swproc[g_nsw] = (WNDPROC)GetWindowLongPtrW(h, GWLP_WNDPROC);
    g_nsw++;
    SetWindowLongPtrW(h, GWLP_WNDPROC, (LONG_PTR)sw_proc);
    slog("window %p is two eyes wide", (void *)h);
}

/* ---- user32 replacements ---- */
#define ORIG(ret, name, ...) ret(WINAPI *o_##name)(__VA_ARGS__)
ORIG(BOOL, GetMonitorInfoW, HMONITOR, LPMONITORINFO);
ORIG(BOOL, GetMonitorInfoA, HMONITOR, LPMONITORINFO);
ORIG(BOOL, EnumDisplaySettingsA, LPCSTR, DWORD, DEVMODEA *);
ORIG(BOOL, EnumDisplaySettingsW, LPCWSTR, DWORD, DEVMODEW *);
ORIG(BOOL, EnumDisplayMonitors, HDC, LPCRECT, MONITORENUMPROC, LPARAM);
ORIG(HMONITOR, MonitorFromRect, LPCRECT, DWORD);
ORIG(BOOL, GetWindowRect, HWND, LPRECT);
ORIG(BOOL, GetClientRect, HWND, LPRECT);
ORIG(BOOL, SetWindowPos, HWND, HWND, int, int, int, int, UINT);
ORIG(HWND, CreateWindowExW, DWORD, LPCWSTR, LPCWSTR, DWORD, int, int, int, int, HWND, HMENU, HINSTANCE, LPVOID);
ORIG(HWND, CreateWindowExA, DWORD, LPCSTR, LPCSTR, DWORD, int, int, int, int, HWND, HMENU, HINSTANCE, LPVOID);
ORIG(BOOL, GetCursorPos, LPPOINT);
ORIG(BOOL, GetWindowPlacement, HWND, WINDOWPLACEMENT *);
ORIG(BOOL, SetWindowPlacement, HWND, const WINDOWPLACEMENT *);
#undef ORIG

void halve_monitor(HMONITOR hm, LPMONITORINFO mi)
{
    if (g_on && hm == g_hmon) {
        mi->rcMonitor.right = mi->rcMonitor.left + g_vw;
        mi->rcWork.left = r2v(mi->rcWork.left);
        mi->rcWork.right = r2v(mi->rcWork.right);
    }
}
BOOL WINAPI h_GetMonitorInfoW(HMONITOR hm, LPMONITORINFO mi)
{
    BOOL r = o_GetMonitorInfoW(hm, mi);
    if (r) halve_monitor(hm, mi);
    return r;
}
BOOL WINAPI h_GetMonitorInfoA(HMONITOR hm, LPMONITORINFO mi)
{
    BOOL r = o_GetMonitorInfoA(hm, mi);
    if (r) halve_monitor(hm, mi);
    return r;
}
BOOL WINAPI h_EnumDisplaySettingsW(LPCWSTR dev, DWORD n, DEVMODEW *dm)
{
    BOOL r = o_EnumDisplaySettingsW(dev, n, dm);
    if (r && g_on && dev && !lstrcmpiW(dev, g_mondev) && dm->dmPelsWidth >= (DWORD)(g_vw * 2) - 1) dm->dmPelsWidth /= 2;
    return r;
}
BOOL WINAPI h_EnumDisplaySettingsA(LPCSTR dev, DWORD n, DEVMODEA *dm)
{
    BOOL r = o_EnumDisplaySettingsA(dev, n, dm);
    if (r && g_on && dev) {
        WCHAR w[32];
        MultiByteToWideChar(CP_ACP, 0, dev, -1, w, 32);
        if (!lstrcmpiW(w, g_mondev) && dm->dmPelsWidth >= (DWORD)(g_vw * 2) - 1) dm->dmPelsWidth /= 2;
    }
    return r;
}
struct EnumCtx {
    MONITORENUMPROC cb;
    LPARAM p;
};
BOOL CALLBACK enum_wrap(HMONITOR h, HDC dc, LPRECT r, LPARAM p)
{
    auto *c = (EnumCtx *)p;
    RECT v = *r;
    if (g_on && h == g_hmon) v.right = v.left + g_vw;
    return c->cb(h, dc, &v, c->p);
}
BOOL WINAPI h_EnumDisplayMonitors(HDC dc, LPCRECT clip, MONITORENUMPROC cb, LPARAM p)
{
    EnumCtx c = {cb, p};
    return o_EnumDisplayMonitors(dc, clip, enum_wrap, (LPARAM)&c);
}
HMONITOR WINAPI h_MonitorFromRect(LPCRECT r, DWORD f)
{
    RECT x = *r;
    x.left = v2r(x.left);
    x.right = v2r(x.right);
    return o_MonitorFromRect(&x, f);
}
BOOL WINAPI h_GetWindowRect(HWND h, LPRECT r)
{
    BOOL ok = o_GetWindowRect(h, r);
    if (ok && is_scaled(h)) {
        r->left = r2v(r->left);
        r->right = r2v(r->right);
    }
    return ok;
}
BOOL WINAPI h_GetClientRect(HWND h, LPRECT r)
{
    BOOL ok = o_GetClientRect(h, r);
    if (ok && is_scaled(h)) r->right /= 2;
    return ok;
}
// M4DX_STEREO_PLACE=1: a big top-level window the game puts on another monitor (UE4 opens on the primary one)
// is moved onto the SBS monitor's left eye, so games without a monitor setting can run in stereo too.
bool place_on()
{
    static int v = -1;
    if (v < 0) { const char *e = std::getenv("M4DX_STEREO_PLACE"); v = e && *e && std::strcmp(e, "0") ? 1 : 0; }
    return v == 1;
}
bool place(int &x, int &y, int w)
{
    if (!g_on || !place_on() || on_mon_v(x) || w == CW_USEDEFAULT || w < 640) return false;
    x = g_mon.left;
    y = g_mon.top;
    return true;
}
bool target_on_mon(HWND h, int x, UINT fl)
{
    if (!(fl & SWP_NOMOVE)) return on_mon_v(x);
    RECT r;
    return o_GetWindowRect(h, &r) && on_mon_r(r.left);
}
BOOL WINAPI h_SetWindowPos(HWND h, HWND after, int x, int y, int cx, int cy, UINT fl)
{
    if (g_on && !GetParent(h) && !(fl & SWP_NOMOVE) && !(fl & SWP_NOSIZE) && place(x, y, cx))
        slog("placed window on the SBS monitor (M4DX_STEREO_PLACE)");
    if (g_on && !GetParent(h) && target_on_mon(h, x, fl)) {
        sw_add(h);
        if (!(fl & SWP_NOSIZE) && cx > g_vw) cx = g_vw; // sized from the real monitor: one eye at most
        int nx = (fl & SWP_NOMOVE) ? x : v2r(x), ncx = (fl & SWP_NOSIZE) ? cx : cx * 2;
        return o_SetWindowPos(h, after, nx, y, ncx, cy, fl);
    }
    return o_SetWindowPos(h, after, x, y, cx, cy, fl);
}
HWND WINAPI h_CreateWindowExW(DWORD ex, LPCWSTR cls, LPCWSTR name, DWORD st, int x, int y, int w, int ht, HWND par,
                              HMENU m, HINSTANCE hi, LPVOID p)
{
    if (!par && x != CW_USEDEFAULT && place(x, y, w)) slog("placed new window on the SBS monitor (M4DX_STEREO_PLACE)");
    bool scale = g_on && !par && x != CW_USEDEFAULT && on_mon_v(x);
    HWND h = o_CreateWindowExW(ex, cls, name, st, scale ? v2r(x) : x, y, scale && w != CW_USEDEFAULT ? w * 2 : w, ht,
                               par, m, hi, p);
    if (scale && h) sw_add(h);
    return h;
}
HWND WINAPI h_CreateWindowExA(DWORD ex, LPCSTR cls, LPCSTR name, DWORD st, int x, int y, int w, int ht, HWND par,
                              HMENU m, HINSTANCE hi, LPVOID p)
{
    if (!par && x != CW_USEDEFAULT && place(x, y, w)) slog("placed new window on the SBS monitor (M4DX_STEREO_PLACE)");
    bool scale = g_on && !par && x != CW_USEDEFAULT && on_mon_v(x);
    HWND h = o_CreateWindowExA(ex, cls, name, st, scale ? v2r(x) : x, y, scale && w != CW_USEDEFAULT ? w * 2 : w, ht,
                               par, m, hi, p);
    if (scale && h) sw_add(h);
    return h;
}
BOOL WINAPI h_GetCursorPos(LPPOINT p)
{
    BOOL r = o_GetCursorPos(p);
    if (r) p->x = r2vp(p->x);
    return r;
}
BOOL WINAPI h_GetWindowPlacement(HWND h, WINDOWPLACEMENT *wp)
{
    BOOL r = o_GetWindowPlacement(h, wp);
    if (r && is_scaled(h)) {
        wp->rcNormalPosition.left = r2v(wp->rcNormalPosition.left);
        wp->rcNormalPosition.right = r2v(wp->rcNormalPosition.right);
    }
    return r;
}
BOOL WINAPI h_SetWindowPlacement(HWND h, const WINDOWPLACEMENT *wp)
{
    if (!is_scaled(h)) return o_SetWindowPlacement(h, wp);
    WINDOWPLACEMENT x = *wp;
    x.rcNormalPosition.left = v2r(x.rcNormalPosition.left);
    x.rcNormalPosition.right = v2r(x.rcNormalPosition.right);
    return o_SetWindowPlacement(h, &x);
}

/* ---- import-table patching ---- */
int patch_iat(HMODULE mod, const char *dll, const char *fn, void *hook, void **orig)
{
    if (!mod) return 0;
    auto *b = (BYTE *)mod;
    auto *nt = (IMAGE_NT_HEADERS *)(b + ((IMAGE_DOS_HEADER *)b)->e_lfanew);
    IMAGE_DATA_DIRECTORY dd = nt->OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_IMPORT];
    if (!dd.VirtualAddress) return 0;
    int n = 0;
    for (auto *d = (IMAGE_IMPORT_DESCRIPTOR *)(b + dd.VirtualAddress); d->Name; d++) {
        if (lstrcmpiA((char *)(b + d->Name), dll)) continue;
        auto *ot = (IMAGE_THUNK_DATA *)(b + (d->OriginalFirstThunk ? d->OriginalFirstThunk : d->FirstThunk));
        auto *ft = (IMAGE_THUNK_DATA *)(b + d->FirstThunk);
        for (; ot->u1.AddressOfData; ot++, ft++) {
            if (IMAGE_SNAP_BY_ORDINAL(ot->u1.Ordinal)) continue;
            auto *ibn = (IMAGE_IMPORT_BY_NAME *)(b + ot->u1.AddressOfData);
            if (std::strcmp((char *)ibn->Name, fn)) continue;
            DWORD op;
            VirtualProtect(&ft->u1.Function, sizeof(void *), PAGE_READWRITE, &op);
            ft->u1.Function = (ULONG_PTR)hook;
            VirtualProtect(&ft->u1.Function, sizeof(void *), op, &op);
            n++;
        }
    }
    return n;
}

} // namespace

/* For M4DX_CALL_STEREO_OUTPUT (dxgi_main.cpp, before the first swapchain): false with M4DX_STEREO unset (no
 * call is made); otherwise fills `p`, eyes = 2 only if the hooks are on, so that the unix side makes the
 * drawable two eyes wide exactly when the game was told it is one eye wide. */
extern "C" bool m4dx_stereo_output(m4dx_stereo_output_params *p)
{
    if (!g_set) return false;
    *p = {};
    p->eyes = g_on ? 2 : 1;
    p->hooks = (uint32_t)g_hooks;
    p->monitor_x = g_mon.left;
    p->monitor_y = g_mon.top;
    p->monitor_w = (uint32_t)(g_mon.right - g_mon.left);
    p->monitor_h = (uint32_t)(g_mon.bottom - g_mon.top);
    p->eye_w = (uint32_t)g_vw;
    return true;
}

/* For dxgi's outputs (dxgi_main.cpp): the SBS monitor as the game sees it, one eye wide (no-ops when off). */
extern "C" void m4dx_stereo_virtual_rect(HMONITOR m, RECT *r)
{
    if (g_on && m == g_hmon) r->right = r->left + g_vw;
}
extern "C" void m4dx_stereo_virtual_mode(HMONITOR m, UINT *width)
{
    if (g_on && m == g_hmon && *width >= (UINT)(g_vw * 2) - 1) *width /= 2;
}

extern "C" void m4dx_stereo_init()
{
    const char *v = std::getenv("M4DX_STEREO");
    if (!v || !*v || !std::strcmp(v, "0")) return;
    g_set = true;
    // Retry briefly: on 2026-12-16 one Returnal launch of five saw no SBS monitor at this point (the next one did).
    // 2026-12-19: 2 s were not always enough (a Hellblade run right after the driver reconnected the virtual screen):
    // up to 8 s, and from 4 s on without the M4DX_STEREO_MONITOR_X filter.
    for (int i = 0; i < 80 && !g_on; i++) {
        if (i) Sleep(100);
        if (i == 40 && std::getenv("M4DX_STEREO_MONITOR_X")) {
            g_any_x = true;
            slog("no SBS monitor at M4DX_STEREO_MONITOR_X=%s after 4 s (seen:%s): taking any side-by-side monitor",
                 std::getenv("M4DX_STEREO_MONITOR_X"), g_seen);
        }
        g_seen[0] = 0;
        EnumDisplayMonitors(nullptr, nullptr, find_mon, 0);
    }
    if (!g_on) {
        slog("M4DX_STEREO=%s but no full side-by-side monitor (width/height >= %d/10; seen:%s): off", v, min_aspect10(), g_seen);
        return;
    }
    slog("monitor %ls at %ld,%ld %ldx%ld: the game sees one eye, %dx%ld", g_mondev, g_mon.left, g_mon.top,
         g_mon.right - g_mon.left, g_mon.bottom - g_mon.top, g_vw, g_mon.bottom - g_mon.top);
    HMODULE u = GetModuleHandleA("user32.dll");
    HMODULE exe = GetModuleHandleW(nullptr);
    int n = 0;
    // The exe, and with M4DX_STEREO_MODULES=all every loaded module outside the Windows directory: modular Unreal
    // builds (Satisfactory) call user32 from their engine DLLs (ApplicationCore), not from the exe.
    HMODULE mods[1024];
    int nm = 0;
    mods[nm++] = exe;
    const char *mm = std::getenv("M4DX_STEREO_MODULES");
    if (mm && !std::strcmp(mm, "all")) {
        HMODULE all[1024];
        DWORD need = 0;
        WCHAR windir[MAX_PATH], path[MAX_PATH];
        UINT wl = GetWindowsDirectoryW(windir, MAX_PATH);
        HMODULE self = nullptr;
        GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                           (LPCWSTR)&m4dx_stereo_init, &self);
        if (K32EnumProcessModules(GetCurrentProcess(), all, sizeof all, &need))
            for (DWORD i = 0; i < need / sizeof(HMODULE) && nm < 1024; i++) {
                if (all[i] == exe || all[i] == self) continue;
                if (!GetModuleFileNameW(all[i], path, MAX_PATH) || !_wcsnicmp(path, windir, wl)) continue;
                mods[nm++] = all[i];
            }
    }
#define H(f)                                                         \
    o_##f = (decltype(o_##f))GetProcAddress(u, #f);                  \
    if (o_##f)                                                       \
        for (int i = 0; i < nm; i++) n += patch_iat(mods[i], "USER32.dll", #f, (void *)h_##f, nullptr);
    H(GetMonitorInfoW) H(GetMonitorInfoA) H(EnumDisplaySettingsA) H(EnumDisplaySettingsW) H(EnumDisplayMonitors)
    H(MonitorFromRect) H(GetWindowRect) H(GetClientRect) H(SetWindowPos) H(CreateWindowExW) H(CreateWindowExA)
    H(GetCursorPos) H(GetWindowPlacement) H(SetWindowPlacement)
#undef H
    if (nm > 1) slog("M4DX_STEREO_MODULES=all: %d modules scanned", nm);
    g_hooks = n;
    slog("%d user32 imports of the game patched", n);
}

BOOL WINAPI DllMain(HINSTANCE, DWORD reason, LPVOID)
{
    if (reason == DLL_PROCESS_ATTACH) m4dx_stereo_init();
    return TRUE;
}
