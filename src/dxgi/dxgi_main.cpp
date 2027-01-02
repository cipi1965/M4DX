/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * dxgi.dll, P1 scope: factory, one adapter (the Metal device), flip-model swapchains for
 * D3D12 command queues on a CAMetalLayer.
 */
#include <windows.h>
#include <dxgi1_6.h>
#include <d3d12.h>
#include <algorithm>
#include <atomic>
#include <cmath>
#include <cstdlib>
#include <cstring>
#include <cwchar>
#include <vector>

#include "com.h"
#include "m4dx_private.h"
#include "stubs_dxgi.h"

extern "C" bool m4dx_stereo_output(m4dx_stereo_output_params *p); /* stereo_win.cpp */
extern "C" void m4dx_stereo_virtual_rect(HMONITOR m, RECT *r);  /* stereo_win.cpp */
extern "C" void m4dx_stereo_virtual_mode(HMONITOR m, UINT *width); /* stereo_win.cpp */

using namespace m4dx;

// Named, not anonymous: M4DX_HOOKABLE (com.h) needs external linkage on ARM64EC.
namespace m4dx_dxgi_impl {

class Factory;

/* M4DX_HDR=1 (opt-in, research/hdr.md): HDR10 and scRGB output through CAMetalLayer EDR. Without it the
 * outputs report SDR, swapchains accept only G22_NONE_P709 and SetHDRMetaData is ignored, as before.
 * M4DX_HDR_LOG=1: what GetDesc1 reports and what each colour-space call does (the unix side logs the layer). */
bool hdr_enabled()
{
    static const bool on = [] { const char *e = std::getenv("M4DX_HDR"); return e && !std::strcmp(e, "1"); }();
    return on;
}
bool hdr_log()
{
    static const bool on = [] { const char *e = std::getenv("M4DX_HDR_LOG"); return e && !std::strcmp(e, "1"); }();
    return on;
}
/* The swapchain colour spaces M4DX_HDR presents, per back buffer format: HDR10 (PQ, BT.2020) needs
 * R10G10B10A2 (an RGB10A2Unorm drawable), scRGB (linear, BT.709) needs R16G16B16A16_FLOAT (RGBA16Float). */
bool hdr_color_space_ok(DXGI_COLOR_SPACE_TYPE cs, DXGI_FORMAT f)
{
    switch (cs) {
    case DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709: return true;
    case DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020: return f == DXGI_FORMAT_R10G10B10A2_UNORM;
    case DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709: return f == DXGI_FORMAT_R16G16B16A16_FLOAT;
    default: return false;
    }
}

/* ---------------------------------------------------------------- adapter */

class Adapter final : public ComObject<Stub_IDXGIAdapter4> {
public:
    explicit Adapter(Factory *f);
    ~Adapter() override;

    HRESULT STDMETHODCALLTYPE GetParent(REFIID riid, void **out) override;
    HRESULT STDMETHODCALLTYPE EnumOutputs(UINT i, IDXGIOutput **out) override;
    HRESULT STDMETHODCALLTYPE GetDesc(DXGI_ADAPTER_DESC *d) override
    {
        DXGI_ADAPTER_DESC2 d2;
        GetDesc2(&d2);
        std::memcpy(d, &d2, sizeof(*d));
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetDesc1(DXGI_ADAPTER_DESC1 *d) override
    {
        DXGI_ADAPTER_DESC2 d2;
        GetDesc2(&d2);
        std::memcpy(d, &d2, sizeof(*d));
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetDesc2(DXGI_ADAPTER_DESC2 *d) override
    {
        std::memset(d, 0, sizeof(*d));
        MultiByteToWideChar(CP_UTF8, 0, name_, -1, d->Description, ARRAYSIZE(d->Description));
        /* AMD ids by default (1002:66af, the ids D3DMetal reports): engines gate features on the vendor. Unreal
         * Engine 4 turns on HDR output only on an AMD or NVIDIA adapter (Returnal: no CheckColorSpaceSupport /
         * SetColorSpace1 call with Apple's id, HDR10 with these). M4DX_VENDOR=apple: Apple's id (106b:4d34), the
         * default before 2026-12-13. M4DX_VENDOR=nvidia: NVIDIA ids (10de:2484, an RTX 3070), for A/B runs and for
         * games that offer DLSS only on NVIDIA. M4DX_DIAG_VENDOR=amd, the older diagnostic, is the default now. */
        static const int vendor = [] {
            const char *e = std::getenv("M4DX_VENDOR");
            return !e ? 0 : !std::strcmp(e, "apple") ? 1 : !std::strcmp(e, "nvidia") ? 2 : 0;
        }();
        if (vendor == 1) {
            d->VendorId = 0x106b; /* Apple */
            d->DeviceId = 0x4d34;
        } else if (vendor == 2) {
            d->VendorId = 0x10de; /* NVIDIA */
            d->DeviceId = 0x2484;
        } else {
            d->VendorId = 0x1002; /* AMD */
            d->DeviceId = 0x66af;
        }
        d->DedicatedVideoMemory = memory_;
        d->SharedSystemMemory = memory_;
        d->AdapterLuid.LowPart = 0x4d344458;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetDesc3(DXGI_ADAPTER_DESC3 *d) override
    {
        DXGI_ADAPTER_DESC2 d2;
        GetDesc2(&d2);
        std::memset(d, 0, sizeof(*d));
        std::memcpy(d->Description, d2.Description, sizeof(d->Description));
        d->VendorId = d2.VendorId;
        d->DeviceId = d2.DeviceId;
        d->DedicatedVideoMemory = d2.DedicatedVideoMemory;
        d->SharedSystemMemory = d2.SharedSystemMemory;
        d->AdapterLuid = d2.AdapterLuid;
        return S_OK;
    }
    /* How games read the driver's version (they ask for IDXGIDevice). There is no Windows driver here: the highest
     * version, so that no minimum-version check calls it too old. */
    HRESULT STDMETHODCALLTYPE CheckInterfaceSupport(REFGUID guid, LARGE_INTEGER *version) override
    {
        if (guid != __uuidof(IDXGIDevice))
            return DXGI_ERROR_UNSUPPORTED;
        if (version)
            version->QuadPart = -1;
        return S_OK;
    }
    /* The budget (QueryVideoMemoryInfo) never changes, so the event is set once, at registration, for apps that read the
     * first budget when it fires. */
    HRESULT STDMETHODCALLTYPE RegisterVideoMemoryBudgetChangeNotificationEvent(HANDLE event, DWORD *cookie) override
    {
        static std::atomic<DWORD> next{ 1 };
        if (!event || !cookie)
            return E_INVALIDARG;
        *cookie = next++;
        SetEvent(event);
        return S_OK;
    }
    void STDMETHODCALLTYPE UnregisterVideoMemoryBudgetChangeNotification(DWORD) override {}
    /* A hint to the OS video memory manager with no Metal equivalent: accept it. UE4 treats E_NOTIMPL here as fatal
     * (Returnal: WindowsD3D12Device.cpp, SetVideoMemoryReservation ... failed). */
    HRESULT STDMETHODCALLTYPE SetVideoMemoryReservation(UINT node, DXGI_MEMORY_SEGMENT_GROUP, UINT64) override
    {
        return node ? DXGI_ERROR_INVALID_CALL : S_OK;
    }
    HRESULT STDMETHODCALLTYPE QueryVideoMemoryInfo(UINT, DXGI_MEMORY_SEGMENT_GROUP group, DXGI_QUERY_VIDEO_MEMORY_INFO *info) override
    {
        std::memset(info, 0, sizeof(*info));
        info->Budget = memory_;
        /* M4DX_DIAG_BUDGET_MUL=<n> (diagnostic): local-segment budget x n (D3DMetal reports 2x the working set). */
        static const UINT64 mul = [] { const char *e = std::getenv("M4DX_DIAG_BUDGET_MUL"); long v = e ? std::atol(e) : 0; return (UINT64)(v > 1 ? v : 1); }();
        if (group == DXGI_MEMORY_SEGMENT_GROUP_LOCAL) info->Budget *= mul;
        return S_OK;
    }

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(IDXGIObject) || riid == __uuidof(IDXGIAdapter) ||
            riid == __uuidof(IDXGIAdapter1) || riid == __uuidof(IDXGIAdapter2) || riid == __uuidof(IDXGIAdapter3) ||
            riid == __uuidof(IDXGIAdapter4))
            return static_cast<IDXGIAdapter4 *>(this);
        return nullptr;
    }

private:
    Factory *factory_;
    char name_[128] = "Apple GPU";
    uint64_t memory_ = 0;
};

/* ---------------------------------------------------------------- outputs */

/* One output per monitor, primary first (DXGI's output 0 holds the desktop origin), as Wine's dxgi and
 * D3DMetal report them: games read the desktop rect, the mode list and the containing output from here
 * (exclusive fullscreen, resolution menus). Display modes come from EnumDisplaySettingsEx; we never change
 * the display mode (see SwapChain::SetFullscreenState). M4DX_DXGI_OUTPUTS=0: no outputs, as before. */
bool outputs_enabled()
{
    static const bool on = [] { const char *e = std::getenv("M4DX_DXGI_OUTPUTS"); return !(e && !std::strcmp(e, "0")); }();
    return on;
}

BOOL CALLBACK collect_monitor(HMONITOR m, HDC, LPRECT, LPARAM p)
{
    reinterpret_cast<std::vector<HMONITOR> *>(p)->push_back(m);
    return TRUE;
}

std::vector<HMONITOR> monitors()
{
    std::vector<HMONITOR> v;
    EnumDisplayMonitors(nullptr, nullptr, collect_monitor, (LPARAM)&v);
    for (size_t i = 0; i < v.size(); i++) {
        MONITORINFO mi = { sizeof(mi) };
        if (GetMonitorInfoW(v[i], &mi) && (mi.dwFlags & MONITORINFOF_PRIMARY) && i) {
            std::swap(v[0], v[i]);
            break;
        }
    }
    return v;
}

bool mode_format(DXGI_FORMAT f)
{
    switch (f) {
    case DXGI_FORMAT_R8G8B8A8_UNORM: case DXGI_FORMAT_R8G8B8A8_UNORM_SRGB: case DXGI_FORMAT_B8G8R8A8_UNORM:
    case DXGI_FORMAT_B8G8R8A8_UNORM_SRGB: case DXGI_FORMAT_B8G8R8X8_UNORM: case DXGI_FORMAT_R10G10B10A2_UNORM:
    case DXGI_FORMAT_R16G16B16A16_FLOAT:
        return true;
    default:
        return false;
    }
}

class Output final : public ComObject<Stub_IDXGIOutput6> {
public:
    Output(Factory *f, HMONITOR m);
    ~Output() override;

    HMONITOR monitor() const { return monitor_; }
    RECT desktop() const
    {
        MONITORINFO mi = { sizeof(mi) };
        if (!GetMonitorInfoW(monitor_, &mi))
            SetRect(&mi.rcMonitor, 0, 0, GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
        m4dx_stereo_virtual_rect(monitor_, &mi.rcMonitor);
        return mi.rcMonitor;
    }

    HRESULT STDMETHODCALLTYPE GetParent(REFIID riid, void **out) override;
    HRESULT STDMETHODCALLTYPE GetDesc(DXGI_OUTPUT_DESC *d) override
    {
        if (!d)
            return E_INVALIDARG;
        std::memset(d, 0, sizeof(*d));
        MONITORINFOEXW mi = {};
        mi.cbSize = sizeof(mi);
        GetMonitorInfoW(monitor_, &mi);
        std::memcpy(d->DeviceName, mi.szDevice, sizeof(d->DeviceName));
        d->DesktopCoordinates = desktop();
        d->AttachedToDesktop = TRUE;
        d->Rotation = DXGI_MODE_ROTATION_IDENTITY;
        d->Monitor = monitor_;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetDesc1(DXGI_OUTPUT_DESC1 *d) override
    {
        if (!d)
            return E_INVALIDARG;
        DXGI_OUTPUT_DESC o;
        GetDesc(&o);
        std::memset(d, 0, sizeof(*d));
        std::memcpy(d->DeviceName, o.DeviceName, sizeof(d->DeviceName));
        d->DesktopCoordinates = o.DesktopCoordinates;
        d->AttachedToDesktop = o.AttachedToDesktop;
        d->Rotation = o.Rotation;
        d->Monitor = o.Monitor;
        d->BitsPerColor = 8;
        d->ColorSpace = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709; /* the swapchain presents sRGB only */
        const FLOAT prim[4][2] = { { 0.640f, 0.330f }, { 0.300f, 0.600f }, { 0.150f, 0.060f }, { 0.3127f, 0.3290f } };
        std::memcpy(d->RedPrimary, prim[0], sizeof(prim[0]));
        std::memcpy(d->GreenPrimary, prim[1], sizeof(prim[1]));
        std::memcpy(d->BluePrimary, prim[2], sizeof(prim[2]));
        std::memcpy(d->WhitePoint, prim[3], sizeof(prim[3]));
        d->MinLuminance = 0.5f;
        d->MaxLuminance = 270.0f;
        d->MaxFullFrameLuminance = 270.0f;
        if (hdr_enabled())
            hdr_desc(d);
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetDisplayModeList1(DXGI_FORMAT format, UINT, UINT *count, DXGI_MODE_DESC1 *modes) override
    {
        if (!count)
            return DXGI_ERROR_INVALID_CALL;
        std::vector<DXGI_MODE_DESC1> v;
        if (mode_format(format))
            list_modes(format, v);
        if (!modes) {
            *count = (UINT)v.size();
            return S_OK;
        }
        UINT n = *count < v.size() ? *count : (UINT)v.size();
        std::memcpy(modes, v.data(), n * sizeof(*modes));
        if (*count < v.size()) {
            *count = n;
            return DXGI_ERROR_MORE_DATA;
        }
        *count = n;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetDisplayModeList(DXGI_FORMAT format, UINT flags, UINT *count, DXGI_MODE_DESC *modes) override
    {
        if (!count)
            return DXGI_ERROR_INVALID_CALL;
        if (!modes)
            return GetDisplayModeList1(format, flags, count, nullptr);
        std::vector<DXGI_MODE_DESC1> v(*count ? *count : 1);
        HRESULT hr = GetDisplayModeList1(format, flags, count, v.data());
        for (UINT i = 0; SUCCEEDED(hr) && i < *count; i++)
            std::memcpy(&modes[i], &v[i], sizeof(modes[i])); /* DXGI_MODE_DESC1 = DXGI_MODE_DESC + Stereo */
        return hr;
    }
    HRESULT STDMETHODCALLTYPE FindClosestMatchingMode1(const DXGI_MODE_DESC1 *want, DXGI_MODE_DESC1 *got, IUnknown *device) override
    {
        if (!want || !got)
            return DXGI_ERROR_INVALID_CALL;
        if ((!want->Width) != (!want->Height) || (!want->RefreshRate.Numerator) != (!want->RefreshRate.Denominator))
            return DXGI_ERROR_INVALID_CALL;
        if (want->Format == DXGI_FORMAT_UNKNOWN && !device)
            return DXGI_ERROR_INVALID_CALL;
        DXGI_FORMAT f = want->Format != DXGI_FORMAT_UNKNOWN && mode_format(want->Format) ? want->Format : DXGI_FORMAT_R8G8B8A8_UNORM;
        std::vector<DXGI_MODE_DESC1> v;
        list_modes(f, v);
        if (v.empty())
            return DXGI_ERROR_NOT_FOUND;
        RECT dr = desktop();
        LONG ww = want->Width ? (LONG)want->Width : dr.right - dr.left, wh = want->Height ? (LONG)want->Height : dr.bottom - dr.top;
        double hz = want->RefreshRate.Denominator ? (double)want->RefreshRate.Numerator / want->RefreshRate.Denominator : 0;
        const DXGI_MODE_DESC1 *best = nullptr;
        double best_score = 0;
        for (auto &m : v) {
            double mhz = (double)m.RefreshRate.Numerator / m.RefreshRate.Denominator;
            /* Size first, then the refresh rate (the highest when none is asked for). */
            double score = (double)(std::abs((LONG)m.Width - ww) + std::abs((LONG)m.Height - wh)) * 1e6 + (hz ? std::abs(mhz - hz) : 1000 - mhz);
            if (!best || score < best_score) {
                best = &m;
                best_score = score;
            }
        }
        *got = *best;
        if (want->Format != DXGI_FORMAT_UNKNOWN)
            got->Format = want->Format;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE FindClosestMatchingMode(const DXGI_MODE_DESC *want, DXGI_MODE_DESC *got, IUnknown *device) override
    {
        if (!want || !got)
            return DXGI_ERROR_INVALID_CALL;
        DXGI_MODE_DESC1 w1 = {}, g1 = {};
        std::memcpy(&w1, want, sizeof(*want));
        HRESULT hr = FindClosestMatchingMode1(&w1, &g1, device);
        if (SUCCEEDED(hr))
            std::memcpy(got, &g1, sizeof(*got));
        return hr;
    }
    HRESULT STDMETHODCALLTYPE WaitForVBlank() override
    {
        /* No vblank to wait for from here: sleep to the next refresh period boundary. */
        DEVMODEW dm = {};
        dm.dmSize = sizeof(dm);
        MONITORINFOEXW mi = {};
        mi.cbSize = sizeof(mi);
        GetMonitorInfoW(monitor_, &mi);
        DWORD hz = EnumDisplaySettingsW(mi.szDevice, ENUM_CURRENT_SETTINGS, &dm) && dm.dmDisplayFrequency > 1 ? dm.dmDisplayFrequency : 60;
        LARGE_INTEGER now, freq;
        QueryPerformanceCounter(&now);
        QueryPerformanceFrequency(&freq);
        LONGLONG period = freq.QuadPart / hz, left = period - now.QuadPart % period;
        Sleep((DWORD)((left * 1000 + freq.QuadPart - 1) / freq.QuadPart)); /* rounded up: not before the boundary */
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE TakeOwnership(IUnknown *device, WINBOOL) override { return device ? S_OK : DXGI_ERROR_INVALID_CALL; }
    void STDMETHODCALLTYPE ReleaseOwnership() override {}
    HRESULT STDMETHODCALLTYPE GetGammaControlCapabilities(DXGI_GAMMA_CONTROL_CAPABILITIES *caps) override
    {
        if (!caps)
            return E_INVALIDARG;
        std::memset(caps, 0, sizeof(*caps));
        caps->ScaleAndOffsetSupported = FALSE;
        caps->MaxConvertedValue = 1.0f;
        caps->MinConvertedValue = 0.0f;
        caps->NumGammaControlPoints = 256;
        for (UINT i = 0; i < 256; i++)
            caps->ControlPointPositions[i] = i / 255.0f;
        return S_OK;
    }
    /* Accepted, not applied (no gamma ramps on the CAMetalLayer). */
    HRESULT STDMETHODCALLTYPE SetGammaControl(const DXGI_GAMMA_CONTROL *g) override
    {
        if (!g)
            return E_INVALIDARG;
        gamma_ = *g;
        have_gamma_ = true;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetGammaControl(DXGI_GAMMA_CONTROL *g) override
    {
        if (!g)
            return E_INVALIDARG;
        if (!have_gamma_) {
            std::memset(g, 0, sizeof(*g));
            g->Scale = { 1, 1, 1 };
            for (UINT i = 0; i < 1025; i++) {
                float v = i / 1024.0f;
                g->GammaCurve[i] = { v, v, v };
            }
            return S_OK;
        }
        *g = gamma_;
        return S_OK;
    }
    WINBOOL STDMETHODCALLTYPE SupportsOverlays() override { return FALSE; }
    HRESULT STDMETHODCALLTYPE CheckOverlaySupport(DXGI_FORMAT, IUnknown *, UINT *flags) override
    {
        if (flags) *flags = 0;
        return DXGI_ERROR_UNSUPPORTED;
    }
    HRESULT STDMETHODCALLTYPE CheckOverlayColorSpaceSupport(DXGI_FORMAT, DXGI_COLOR_SPACE_TYPE, IUnknown *, UINT *flags) override
    {
        if (flags) *flags = 0;
        return DXGI_ERROR_UNSUPPORTED;
    }
    HRESULT STDMETHODCALLTYPE CheckHardwareCompositionSupport(UINT *flags) override
    {
        if (!flags)
            return E_INVALIDARG;
        *flags = 0;
        return S_OK;
    }

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(IDXGIObject) || riid == __uuidof(IDXGIOutput) ||
            riid == __uuidof(IDXGIOutput1) || riid == __uuidof(IDXGIOutput2) || riid == __uuidof(IDXGIOutput3) ||
            riid == __uuidof(IDXGIOutput4) || riid == __uuidof(IDXGIOutput5) || riid == __uuidof(IDXGIOutput6))
            return static_cast<IDXGIOutput6 *>(this);
        return nullptr;
    }

private:
    /* M4DX_HDR=1: an HDR10 description when the macOS screen of this monitor has EDR headroom (NSScreen
     * maximumPotentialExtendedDynamicRangeColorComponentValue > 1), else the SDR one stays. EDR 1.0 is
     * 100 nits (the reference white the layer's CAEDRMetadata uses), so MaxLuminance = potential headroom x 100
     * (e.g. 16 -> 1600 nits on a MacBook Pro XDR display); with a reference preset active, the full-frame level
     * is its headroom x 100. Primaries from the screen's ICC profile (Display P3 if it has none). macOS gives no
     * black level: MinLuminance is a typical 0.005 nits. M4DX_HDR_MAX_NITS=<n> overrides MaxLuminance (and
     * MaxFullFrameLuminance), e.g. to match a game's own peak setting. */
    void hdr_desc(DXGI_OUTPUT_DESC1 *d) const
    {
        MONITORINFO mi = { sizeof(mi) };
        if (!GetMonitorInfoW(monitor_, &mi))
            return;
        m4dx_output_hdr_params p = {};
        p.x = mi.rcMonitor.left;
        p.y = mi.rcMonitor.top;
        p.w = (uint32_t)(mi.rcMonitor.right - mi.rcMonitor.left);
        p.h = (uint32_t)(mi.rcMonitor.bottom - mi.rcMonitor.top);
        LONG st = call(M4DX_CALL_OUTPUT_HDR, &p);
        bool hdr = !st && (p.flags & M4DX_OUTPUT_HDR_EDR);
        if (hdr) {
            d->BitsPerColor = 10;
            d->ColorSpace = DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
            static const FLOAT p3[8] = { 0.680f, 0.320f, 0.265f, 0.690f, 0.150f, 0.060f, 0.3127f, 0.3290f };
            const FLOAT *prim = (p.flags & M4DX_OUTPUT_HDR_PRIMARIES) ? p.primaries : p3;
            std::memcpy(d->RedPrimary, prim + 0, sizeof(d->RedPrimary));
            std::memcpy(d->GreenPrimary, prim + 2, sizeof(d->GreenPrimary));
            std::memcpy(d->BluePrimary, prim + 4, sizeof(d->BluePrimary));
            std::memcpy(d->WhitePoint, prim + 6, sizeof(d->WhitePoint));
            FLOAT peak = p.max_potential_edr * 100.0f;
            static const FLOAT forced = [] { const char *e = std::getenv("M4DX_HDR_MAX_NITS"); return e ? (FLOAT)std::atof(e) : 0.0f; }();
            if (forced > 0)
                peak = forced;
            d->MinLuminance = 0.005f;
            d->MaxLuminance = peak;
            d->MaxFullFrameLuminance = forced <= 0 && p.max_reference_edr > 1 ? std::min(peak, p.max_reference_edr * 100.0f) : peak;
        }
        if (hdr_log()) {
            static LONG last = -1; /* log on change */
            LONG key = hdr ? (LONG)(d->MaxLuminance * 16) : 0;
            if (InterlockedExchange(&last, key) != key)
                M4DX_LOG("hdr: output (%ld,%ld) %ux%u: screen %u flags %#x status %#lx, EDR potential %.2f reference %.2f now %.2f -> %s, %u bits, "
                         "luminance %.3f..%.0f nits (full frame %.0f), primaries R %.4f,%.4f G %.4f,%.4f B %.4f,%.4f W %.4f,%.4f",
                         mi.rcMonitor.left, mi.rcMonitor.top, p.w, p.h, p.screen_index, p.flags, (unsigned long)st, p.max_potential_edr,
                         p.max_reference_edr, p.max_edr, hdr ? "G2084_NONE_P2020 (HDR10)" : "G22_NONE_P709 (SDR, no EDR headroom)",
                         d->BitsPerColor, d->MinLuminance, d->MaxLuminance, d->MaxFullFrameLuminance, d->RedPrimary[0], d->RedPrimary[1],
                         d->GreenPrimary[0], d->GreenPrimary[1], d->BluePrimary[0], d->BluePrimary[1], d->WhitePoint[0], d->WhitePoint[1]);
        }
    }

    /* The 32-bit desktop modes, ascending by width, height and refresh rate, without duplicates. */
    void list_modes(DXGI_FORMAT format, std::vector<DXGI_MODE_DESC1> &v) const
    {
        MONITORINFOEXW mi = {};
        mi.cbSize = sizeof(mi);
        GetMonitorInfoW(monitor_, &mi);
        DEVMODEW dm = {};
        dm.dmSize = sizeof(dm);
        for (DWORD i = 0; EnumDisplaySettingsExW(mi.szDevice, i, &dm, 0); i++) {
            if (dm.dmBitsPerPel && dm.dmBitsPerPel != 32)
                continue;
            if ((dm.dmFields & DM_DISPLAYORIENTATION) && (dm.dmDisplayOrientation == DMDO_90 || dm.dmDisplayOrientation == DMDO_270))
                continue;
            DXGI_MODE_DESC1 m = {};
            m.Width = dm.dmPelsWidth;
            m.Height = dm.dmPelsHeight;
            m4dx_stereo_virtual_mode(monitor_, &m.Width);
            m.RefreshRate.Numerator = (dm.dmDisplayFrequency > 1 ? dm.dmDisplayFrequency : 60) * 1000;
            m.RefreshRate.Denominator = 1000;
            m.Format = format;
            m.ScanlineOrdering = DXGI_MODE_SCANLINE_ORDER_PROGRESSIVE;
            m.Scaling = DXGI_MODE_SCALING_UNSPECIFIED;
            v.push_back(m);
        }
        DEVMODEW cur = {};
        cur.dmSize = sizeof(cur);
        if (v.empty() && EnumDisplaySettingsW(mi.szDevice, ENUM_CURRENT_SETTINGS, &cur)) {
            RECT r = desktop();
            DXGI_MODE_DESC1 m = {};
            m.Width = r.right - r.left;
            m.Height = r.bottom - r.top;
            m.RefreshRate = { (cur.dmDisplayFrequency > 1 ? cur.dmDisplayFrequency : 60) * 1000, 1000 };
            m.Format = format;
            m.ScanlineOrdering = DXGI_MODE_SCANLINE_ORDER_PROGRESSIVE;
            v.push_back(m);
        }
        std::sort(v.begin(), v.end(), [](const DXGI_MODE_DESC1 &a, const DXGI_MODE_DESC1 &b) {
            if (a.Width != b.Width) return a.Width < b.Width;
            if (a.Height != b.Height) return a.Height < b.Height;
            return a.RefreshRate.Numerator < b.RefreshRate.Numerator;
        });
        v.erase(std::unique(v.begin(), v.end(), [](const DXGI_MODE_DESC1 &a, const DXGI_MODE_DESC1 &b) {
            return a.Width == b.Width && a.Height == b.Height && a.RefreshRate.Numerator == b.RefreshRate.Numerator;
        }), v.end());
    }

    Factory *factory_;
    HMONITOR monitor_;
    DXGI_GAMMA_CONTROL gamma_ = {};
    bool have_gamma_ = false;
};

/* ---------------------------------------------------------------- swapchain */

class SwapChain final : public ComObject<Stub_IDXGISwapChain4>, public IM4DXUnixObject {
public:
    ULONG STDMETHODCALLTYPE AddRef() override { return ComObject::AddRef(); }
    ULONG STDMETHODCALLTYPE Release() override { return ComObject::Release(); }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void **out) override { return ComObject::QueryInterface(riid, out); }
    /* The unix swapchain (tests/hdr reads its layer back with M4DX_CALL_SWAPCHAIN_COLORSPACE); M4DX_HDR=1 only. */
    uint64_t STDMETHODCALLTYPE UnixHandle() override { return sc_; }

    SwapChain(Factory *f, ID3D12CommandQueue *queue, HWND hwnd, const DXGI_SWAP_CHAIN_DESC1 &desc, uint64_t sc,
              std::vector<ID3D12Resource *> buffers, IM4DXDevice *device);
    ~SwapChain() override;

    HRESULT STDMETHODCALLTYPE GetParent(REFIID riid, void **out) override;
    /* The D3D12 device, which overlays ask for here; the queue the swapchain was created with only for its own interfaces. */
    HRESULT STDMETHODCALLTYPE GetDevice(REFIID riid, void **out) override
    {
        HRESULT hr = queue_->GetDevice(riid, out);
        return SUCCEEDED(hr) ? hr : queue_->QueryInterface(riid, out);
    }
    void set_fullscreen_desc(const DXGI_SWAP_CHAIN_FULLSCREEN_DESC &d) { fs_desc_ = d; }
    M4DX_HOOKABLE HRESULT STDMETHODCALLTYPE Present(UINT sync_interval, UINT flags) override
    {
        if (flags & DXGI_PRESENT_TEST)
            return S_OK;
        m4dx_swapchain_present_params p = { sc_, current_, sync_interval };
        HRESULT hr = call(M4DX_CALL_SWAPCHAIN_PRESENT, &p) ? DXGI_STATUS_OCCLUDED : S_OK;
        current_ = (current_ + 1) % (UINT)buffers_.size();
        present_count_++;
        throttle();
        diag_stall();
        return hr;
    }
    /* M4DX_DIAG_STALL_FILE=<windows path> M4DX_DIAG_STALL_MS=<ms> (diagnostic, HZD popping on the M2 Pro): once per
     * process, the first Present after the file exists sleeps <ms> (default 3000) on the app's thread, like the
     * capture snapshot's stall. Checked every 16 presents. Unset: nothing. */
    void diag_stall()
    {
        static const char *file = std::getenv("M4DX_DIAG_STALL_FILE");
        static bool done = false;
        if (!file || !*file || done || (present_count_ & 15))
            return;
        if (GetFileAttributesA(file) == INVALID_FILE_ATTRIBUTES)
            return;
        done = true;
        const char *e = std::getenv("M4DX_DIAG_STALL_MS");
        long ms = e ? std::atol(e) : 3000;
        Sleep((DWORD)(ms > 0 ? ms : 3000));
    }
    M4DX_HOOKABLE HRESULT STDMETHODCALLTYPE Present1(UINT sync_interval, UINT flags, const DXGI_PRESENT_PARAMETERS *) override
    {
        return Present(sync_interval, flags);
    }
    HRESULT STDMETHODCALLTYPE GetBuffer(UINT idx, REFIID riid, void **out) override
    {
        if (idx >= buffers_.size())
            return DXGI_ERROR_INVALID_CALL;
        return buffers_[idx]->QueryInterface(riid, out);
    }
    UINT STDMETHODCALLTYPE GetCurrentBackBufferIndex() override { return current_; }
    M4DX_HOOKABLE HRESULT STDMETHODCALLTYPE ResizeBuffers(UINT count, UINT w, UINT h, DXGI_FORMAT fmt, UINT flags) override
    {
        /* The app must have released every back buffer reference (DXGI rule); ours go now. */
        for (auto *b : buffers_)
            if (b->AddRef() > 2) {
                b->Release();
                M4DX_LOG("ResizeBuffers: back buffers still referenced by the app");
                return DXGI_ERROR_INVALID_CALL;
            } else {
                b->Release();
            }
        if (!count) count = (UINT)buffers_.size();
        if (fmt == DXGI_FORMAT_UNKNOWN) fmt = desc_.Format;
        if (!w || !h) {
            RECT rc;
            GetClientRect(hwnd_, &rc);
            if (!w) w = rc.right - rc.left;
            if (!h) h = rc.bottom - rc.top;
        }
        if (count > M4DX_MAX_BACK_BUFFERS)
            return DXGI_ERROR_INVALID_CALL;
        m4dx_swapchain_resize_params p = {};
        p.swapchain = sc_;
        p.width = w ? w : 1;
        p.height = h ? h : 1;
        p.dxgi_format = fmt;
        p.buffer_count = count;
        if (call(M4DX_CALL_SWAPCHAIN_RESIZE, &p))
            return DXGI_ERROR_INVALID_CALL;
        for (auto *b : buffers_)
            b->Release();
        buffers_.clear();
        desc_.Width = p.width;
        desc_.Height = p.height;
        desc_.Format = fmt;
        desc_.BufferCount = count;
        desc_.Flags = flags;
        if (hdr_enabled() && !hdr_color_space_ok(color_space_, fmt)) {
            /* The unix side has put the layer back to SDR (Swapchain::resize). */
            if (hdr_log())
                M4DX_LOG("hdr: ResizeBuffers to format %u: colour space %u -> G22_NONE_P709 (SDR)", (unsigned)fmt, (unsigned)color_space_);
            color_space_ = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
        }
        M4DX_LOG("swapchain: ResizeBuffers %ux%u, %u buffers, format %u, flags %#x", p.width, p.height, count, (unsigned)fmt, flags);
        log_window("ResizeBuffers");
        D3D12_RESOURCE_DESC rd = {};
        rd.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
        rd.Width = p.width;
        rd.Height = p.height;
        rd.DepthOrArraySize = 1;
        rd.MipLevels = 1;
        rd.Format = fmt;
        rd.SampleDesc.Count = 1;
        rd.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
        for (UINT i = 0; i < count; i++) {
            ID3D12Resource *r = nullptr;
            device_->WrapTexture(p.back_buffers[i], &rd, &r);
            buffers_.push_back(r);
        }
        current_ = 0;
        return S_OK;
    }
    M4DX_HOOKABLE HRESULT STDMETHODCALLTYPE ResizeBuffers1(UINT count, UINT w, UINT h, DXGI_FORMAT fmt, UINT flags, const UINT *, IUnknown *const *) override
    {
        return ResizeBuffers(count, w, h, fmt, flags);
    }
    /* Windowed: the client area takes the mode's size (as in DXGI). Fullscreen: the display mode stays (see
     * SetFullscreenState) and the window keeps covering the output. */
    M4DX_HOOKABLE HRESULT STDMETHODCALLTYPE ResizeTarget(const DXGI_MODE_DESC *mode) override
    {
        if (!mode)
            return DXGI_ERROR_INVALID_CALL;
        if (!outputs_enabled())
            return S_OK;
        if (fullscreen_) {
            cover_output();
            return S_OK;
        }
        if (!mode->Width || !mode->Height)
            return S_OK;
        RECT r = { 0, 0, (LONG)mode->Width, (LONG)mode->Height };
        AdjustWindowRectEx(&r, (DWORD)GetWindowLongW(hwnd_, GWL_STYLE), GetMenu(hwnd_) != nullptr, (DWORD)GetWindowLongW(hwnd_, GWL_EXSTYLE));
        SetWindowPos(hwnd_, nullptr, 0, 0, r.right - r.left, r.bottom - r.top, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetDesc(DXGI_SWAP_CHAIN_DESC *d) override
    {
        std::memset(d, 0, sizeof(*d));
        d->BufferDesc.Width = desc_.Width;
        d->BufferDesc.Height = desc_.Height;
        d->BufferDesc.Format = desc_.Format;
        d->BufferDesc.RefreshRate = fs_desc_.RefreshRate;
        d->BufferDesc.ScanlineOrdering = fs_desc_.ScanlineOrdering;
        d->BufferDesc.Scaling = fs_desc_.Scaling;
        d->SampleDesc = desc_.SampleDesc;
        d->BufferUsage = desc_.BufferUsage;
        d->BufferCount = desc_.BufferCount;
        d->OutputWindow = hwnd_;
        d->Windowed = !fullscreen_;
        d->SwapEffect = desc_.SwapEffect;
        d->Flags = desc_.Flags;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetDesc1(DXGI_SWAP_CHAIN_DESC1 *d) override { *d = desc_; return S_OK; }
    HRESULT STDMETHODCALLTYPE GetHwnd(HWND *h) override { *h = hwnd_; return S_OK; }
    HRESULT STDMETHODCALLTYPE GetFullscreenDesc(DXGI_SWAP_CHAIN_FULLSCREEN_DESC *d) override
    {
        if (!d)
            return E_INVALIDARG;
        *d = fs_desc_; /* as given at creation */
        d->Windowed = !fullscreen_;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetFullscreenState(WINBOOL *fs, IDXGIOutput **target) override
    {
        if (fs) *fs = fullscreen_;
        if (target) {
            *target = fs_output_;
            if (fs_output_) fs_output_->AddRef();
        }
        return S_OK;
    }
    /* "Exclusive" fullscreen as Wine's dxgi does it, without changing the display mode: the window loses its
     * frame and covers the output (topmost); winemac then shows it like a borderless full-screen window (no
     * menu bar or Dock). The buffers keep the size the app gives them; the layer scales them to the window.
     * Leaving restores the window's style and rect. With M4DX_DXGI_OUTPUTS=0 the swapchain stays windowed. */
    M4DX_HOOKABLE HRESULT STDMETHODCALLTYPE SetFullscreenState(WINBOOL fs, IDXGIOutput *target) override
    {
        if (!outputs_enabled()) {
            if (fs)
                M4DX_STUB("exclusive fullscreen (stays windowed, M4DX_DXGI_OUTPUTS=0)");
            return S_OK;
        }
        if (!fs) {
            if (fullscreen_)
                leave_fullscreen();
            return S_OK;
        }
        IDXGIOutput *o = target;
        if (o)
            o->AddRef();
        else if (FAILED(GetContainingOutput(&o)))
            return DXGI_ERROR_NOT_CURRENTLY_AVAILABLE;
        if (!fullscreen_) {
            saved_style_ = GetWindowLongW(hwnd_, GWL_STYLE);
            saved_exstyle_ = GetWindowLongW(hwnd_, GWL_EXSTYLE);
            GetWindowRect(hwnd_, &saved_rect_);
        }
        if (fs_output_)
            fs_output_->Release();
        fs_output_ = o;
        fullscreen_ = true;
        fs_style_ = (saved_style_ | WS_POPUP | WS_SYSMENU) & ~(WS_CAPTION | WS_THICKFRAME);
        fs_exstyle_ = saved_exstyle_ & ~(WS_EX_WINDOWEDGE | WS_EX_CLIENTEDGE);
        SetWindowLongW(hwnd_, GWL_STYLE, fs_style_);
        SetWindowLongW(hwnd_, GWL_EXSTYLE, fs_exstyle_);
        RECT r = cover_output();
        M4DX_LOG("swapchain: fullscreen on (%ld,%ld)-(%ld,%ld), display mode unchanged", r.left, r.top, r.right, r.bottom);
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetContainingOutput(IDXGIOutput **out) override
    {
        if (!out)
            return E_INVALIDARG;
        *out = nullptr;
        if (!outputs_enabled())
            return DXGI_ERROR_UNSUPPORTED;
        if (fs_output_) {
            fs_output_->AddRef();
            *out = fs_output_;
            return S_OK;
        }
        *out = make_output(MonitorFromWindow(hwnd_, MONITOR_DEFAULTTONEAREST));
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetLastPresentCount(UINT *c) override { *c = present_count_; return S_OK; }
    HRESULT STDMETHODCALLTYPE CheckColorSpaceSupport(DXGI_COLOR_SPACE_TYPE cs, UINT *support) override
    {
        if (!hdr_enabled()) {
            *support = cs == DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709 ? DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT : 0;
            return S_OK;
        }
        /* M4DX_HDR: by the back buffer format alone, whatever the screen (macOS tone-maps HDR content to an SDR
         * screen's headroom; games decide on HDR from the output's GetDesc1). */
        if (!support)
            return E_INVALIDARG;
        *support = hdr_color_space_ok(cs, desc_.Format) ? DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT : 0;
        if (hdr_log())
            M4DX_LOG("hdr: CheckColorSpaceSupport(%u) on format %u: %#x", (unsigned)cs, (unsigned)desc_.Format, *support);
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE SetColorSpace1(DXGI_COLOR_SPACE_TYPE cs) override
    {
        if (!hdr_enabled())
            return cs == DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709 ? S_OK : E_INVALIDARG;
        if (!hdr_color_space_ok(cs, desc_.Format)) {
            if (hdr_log())
                M4DX_LOG("hdr: SetColorSpace1(%u) on format %u: E_INVALIDARG", (unsigned)cs, (unsigned)desc_.Format);
            return E_INVALIDARG;
        }
        m4dx_swapchain_colorspace_params p = {};
        p.swapchain = sc_;
        p.op = M4DX_COLORSPACE_OP_SET;
        p.color_space = (uint32_t)cs;
        if (call(M4DX_CALL_SWAPCHAIN_COLORSPACE, &p))
            return E_INVALIDARG;
        color_space_ = cs;
        if (hdr_log())
            M4DX_LOG("hdr: SetColorSpace1(%u) on format %u: layer pixelFormat %u colorspace %u wantsEDR %u EDRMetadata %u", (unsigned)cs,
                     (unsigned)desc_.Format, p.pixel_format, p.layer_cs, p.wants_edr, p.edr_metadata);
        return S_OK;
    }
    /* M4DX_HDR: HDR10 metadata goes to the layer's CAEDRMetadata (used while the colour space is HDR10);
     * NONE clears it. HDR10+ is accepted and not used. */
    HRESULT STDMETHODCALLTYPE SetHDRMetaData(DXGI_HDR_METADATA_TYPE type, UINT size, void *data) override
    {
        if (!hdr_enabled())
            return S_OK;
        m4dx_swapchain_colorspace_params p = {};
        p.swapchain = sc_;
        p.op = M4DX_COLORSPACE_OP_HDR10;
        if (type == DXGI_HDR_METADATA_TYPE_HDR10) {
            if (!data || size < sizeof(DXGI_HDR_METADATA_HDR10))
                return E_INVALIDARG;
            DXGI_HDR_METADATA_HDR10 m;
            std::memcpy(&m, data, sizeof(m));
            p.has_hdr10 = 1;
            const UINT16 prim[8] = { m.RedPrimary[0], m.RedPrimary[1], m.GreenPrimary[0], m.GreenPrimary[1],
                                     m.BluePrimary[0], m.BluePrimary[1], m.WhitePoint[0], m.WhitePoint[1] };
            std::memcpy(p.hdr10_primaries, prim, sizeof(prim));
            p.max_mastering = m.MaxMasteringLuminance;
            p.min_mastering = m.MinMasteringLuminance;
            p.max_cll = m.MaxContentLightLevel;
            p.max_fall = m.MaxFrameAverageLightLevel;
        } else if (type == DXGI_HDR_METADATA_TYPE_HDR10PLUS) {
            M4DX_STUB("SetHDRMetaData(HDR10PLUS) (accepted, not used)");
            return S_OK;
        } else if (type != DXGI_HDR_METADATA_TYPE_NONE) {
            return E_INVALIDARG;
        }
        if (call(M4DX_CALL_SWAPCHAIN_COLORSPACE, &p))
            return E_INVALIDARG;
        if (hdr_log())
            M4DX_LOG("hdr: SetHDRMetaData(%u): mastering %.4f..%u nits, MaxCLL %u, MaxFALL %u -> EDRMetadata %u", (unsigned)type,
                     p.min_mastering * 0.0001, p.max_mastering, p.max_cll, p.max_fall, p.edr_metadata);
        return S_OK;
    }
    /* Frame latency: how many presented frames may still be running on the GPU. Waitable swapchains
     * (DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, default 1) hand the app a semaphore with
     * that many slots, one given back as each presented frame retires; the others (default 3)
     * block in Present instead. */
    HRESULT STDMETHODCALLTYPE SetMaximumFrameLatency(UINT n) override
    {
        if (!n || n > DXGI_MAX_SWAP_CHAIN_BUFFERS)
            return DXGI_ERROR_INVALID_CALL;
        if (n != max_latency_)
            M4DX_LOG("swapchain: SetMaximumFrameLatency(%u)%s", n, retire_ ? " (waitable)" : "");
        if (!retire_) {
            max_latency_ = n;
            return S_OK;
        }
        AcquireSRWLockExclusive(&retire_->lock);
        /* A smaller value: the next slots to come back are kept (Retire::thread). A larger one gives those back
         * first, then new ones. */
        retire_->owed += (LONG)max_latency_ - (LONG)n;
        if (retire_->owed < 0) {
            ReleaseSemaphore(retire_->waitable, -retire_->owed, nullptr);
            retire_->owed = 0;
        }
        max_latency_ = n;
        ReleaseSRWLockExclusive(&retire_->lock);
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetMaximumFrameLatency(UINT *l) override
    {
        if (!l)
            return DXGI_ERROR_INVALID_CALL;
        *l = max_latency_;
        return S_OK;
    }
    HANDLE STDMETHODCALLTYPE GetFrameLatencyWaitableObject() override
    {
        HANDLE h = nullptr;
        if (retire_) /* the app closes what it gets */
            DuplicateHandle(GetCurrentProcess(), retire_->waitable, GetCurrentProcess(), &h, 0, FALSE, DUPLICATE_SAME_ACCESS);
        return h;
    }

private:
    IDXGIOutput *make_output(HMONITOR m);
    /* When the buffers and the window's client area differ (the layer stretches the buffers, but the app's
     * mouse coordinates follow the window): the window as dxgi sees it, for reports like #296. */
    void log_window(const char *when)
    {
        RECT c = {}, w = {};
        GetClientRect(hwnd_, &c);
        GetWindowRect(hwnd_, &w);
        if ((UINT)(c.right - c.left) == desc_.Width && (UINT)(c.bottom - c.top) == desc_.Height)
            return;
        M4DX_LOG("swapchain: %s: buffers %ux%u but window client %ldx%ld (window (%ld,%ld)-(%ld,%ld), style %#lx, %s, dpi %u): stretched",
                 when, desc_.Width, desc_.Height, c.right - c.left, c.bottom - c.top, w.left, w.top, w.right, w.bottom,
                 (unsigned long)GetWindowLongW(hwnd_, GWL_STYLE), fullscreen_ ? "fullscreen" : "windowed", GetDpiForWindow(hwnd_));
    }
    /* Fullscreen: puts the window over the output (its real monitor rect, also under M4DX_STEREO). */
    RECT cover_output()
    {
        DXGI_OUTPUT_DESC od = {};
        fs_output_->GetDesc(&od);
        MONITORINFO mi = { sizeof(mi) };
        RECT r = od.DesktopCoordinates;
        if (od.Monitor && GetMonitorInfoW(od.Monitor, &mi))
            r = mi.rcMonitor;
        SetWindowPos(hwnd_, HWND_TOPMOST, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_FRAMECHANGED | SWP_SHOWWINDOW | SWP_NOACTIVATE);
        return r;
    }
    void leave_fullscreen()
    {
        /* As Wine: give the styles back only if the app hasn't changed them meanwhile. */
        if (GetWindowLongW(hwnd_, GWL_STYLE) == fs_style_)
            SetWindowLongW(hwnd_, GWL_STYLE, saved_style_);
        if (GetWindowLongW(hwnd_, GWL_EXSTYLE) == fs_exstyle_)
            SetWindowLongW(hwnd_, GWL_EXSTYLE, saved_exstyle_);
        HWND after = (saved_exstyle_ & WS_EX_TOPMOST) ? HWND_TOPMOST : HWND_NOTOPMOST;
        SetWindowPos(hwnd_, after, saved_rect_.left, saved_rect_.top, saved_rect_.right - saved_rect_.left,
                     saved_rect_.bottom - saved_rect_.top, SWP_FRAMECHANGED | SWP_NOACTIVATE);
        fullscreen_ = false;
        if (fs_output_)
            fs_output_->Release();
        fs_output_ = nullptr;
        M4DX_LOG("swapchain: fullscreen off");
    }

    bool fullscreen_ = false;
    IDXGIOutput *fs_output_ = nullptr;
    DXGI_SWAP_CHAIN_FULLSCREEN_DESC fs_desc_ = {}; /* refresh rate, scanline order and scaling from creation */
    LONG saved_style_ = 0, saved_exstyle_ = 0, fs_style_ = 0, fs_exstyle_ = 0;
    RECT saved_rect_ = {};

    /* After a present: signal its number on the queue; then either let the retire thread hand the
     * slot back (waitable) or wait here until at most max_latency_ frames are in flight. */
    void throttle()
    {
        if (!frame_fence_)
            return;
        UINT64 n = ++presented_;
        queue_->Signal(frame_fence_, n);
        if (retire_) {
            retire_->presented = n;
            SetEvent(retire_->kick);
            return;
        }
        if (n > max_latency_ && frame_fence_->GetCompletedValue() < n - max_latency_)
            frame_fence_->SetEventOnCompletion(n - max_latency_, nullptr); /* blocks */
    }
    /* Gives a waitable slot back per presented frame whose fence value has completed. The fence
     * value decides, never the wake-up: the completion event is armed once per value, and a wait
     * that times out (frames longer than 100 ms) just re-checks, so a stale SetEvent can't
     * release a slot early.
     * Shared by the swapchain and the thread; the last one out frees it. The swapchain must not wait for the
     * thread to end: threads start and end under the loader lock, so a swapchain released while another thread
     * holds that lock and waits for the releasing one would hang. */
    struct Retire {
        SRWLOCK lock = SRWLOCK_INIT;
        ID3D12Fence *fence = nullptr; /* the swapchain's reference; null once it is gone. Under `lock` */
        LONG owed = 0; /* slots to keep since the latency was lowered. Under `lock` */
        std::atomic<UINT64> presented{ 0 };
        std::atomic<LONG> refs{ 2 };
        HANDLE waitable = nullptr, kick = nullptr;

        /* No thread: null. */
        static Retire *start(ID3D12Fence *fence)
        {
            auto *r = new Retire;
            r->fence = fence;
            r->waitable = CreateSemaphoreW(nullptr, 1, DXGI_MAX_SWAP_CHAIN_BUFFERS, nullptr);
            r->kick = CreateEventW(nullptr, FALSE, FALSE, nullptr);
            HANDLE t = CreateThread(nullptr, 0, thread, r, 0, nullptr);
            if (t) {
                CloseHandle(t);
                return r;
            }
            M4DX_LOG("swapchain: no thread for the waitable object (%lu)", GetLastError());
            r->unref();
            r->unref();
            return nullptr;
        }
        /* After this the thread doesn't touch the fence any more. */
        void stop()
        {
            AcquireSRWLockExclusive(&lock);
            fence = nullptr;
            ReleaseSRWLockExclusive(&lock);
            SetEvent(kick);
            unref();
        }
        void unref()
        {
            if (--refs)
                return;
            CloseHandle(kick);
            CloseHandle(waitable);
            delete this;
        }
        static DWORD WINAPI thread(void *arg)
        {
            auto *r = static_cast<Retire *>(arg);
            HANDLE done = CreateEventW(nullptr, FALSE, FALSE, nullptr);
            UINT64 retired = 0, armed = 0;
            for (;;) {
                HANDLE wait = nullptr;
                AcquireSRWLockExclusive(&r->lock);
                if (!r->fence) {
                    ReleaseSRWLockExclusive(&r->lock);
                    break;
                }
                UINT64 presented = r->presented;
                UINT64 completed = retired < presented ? r->fence->GetCompletedValue() : retired;
                if (completed > presented)
                    completed = presented;
                if (retired >= presented) {
                    wait = r->kick;
                } else if (completed <= retired) {
                    if (armed != retired + 1) {
                        r->fence->SetEventOnCompletion(retired + 1, done);
                        armed = retired + 1;
                    }
                    wait = done;
                } else {
                    LONG back = (LONG)(completed - retired);
                    LONG kept = back < r->owed ? back : r->owed;
                    r->owed -= kept;
                    if (back > kept)
                        ReleaseSemaphore(r->waitable, back - kept, nullptr);
                    retired = completed;
                }
                ReleaseSRWLockExclusive(&r->lock);
                if (wait)
                    WaitForSingleObject(wait, 100);
            }
            CloseHandle(done);
            r->unref();
            return 0;
        }
    };

    ID3D12Fence *frame_fence_ = nullptr;
    std::atomic<UINT64> presented_{ 0 };
    UINT max_latency_ = 3;
    Retire *retire_ = nullptr; /* waitable swapchains only */

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(IDXGIObject) || riid == __uuidof(IDXGIDeviceSubObject) ||
            riid == __uuidof(IDXGISwapChain) || riid == __uuidof(IDXGISwapChain1) || riid == __uuidof(IDXGISwapChain2) ||
            riid == __uuidof(IDXGISwapChain3) || riid == __uuidof(IDXGISwapChain4))
            return static_cast<IDXGISwapChain3 *>(this);
        if (riid == __uuidof(IM4DXUnixObject) && hdr_enabled())
            return static_cast<IM4DXUnixObject *>(this);
        return nullptr;
    }

private:
    Factory *factory_;
    ID3D12CommandQueue *queue_;
    HWND hwnd_;
    DXGI_SWAP_CHAIN_DESC1 desc_;
    uint64_t sc_;
    std::vector<ID3D12Resource *> buffers_;
    UINT current_ = 0;
    UINT present_count_ = 0;
    IM4DXDevice *device_;
    DXGI_COLOR_SPACE_TYPE color_space_ = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709; /* M4DX_HDR */
};

/* ---------------------------------------------------------------- factory */

class Factory final : public ComObject<Stub_IDXGIFactory7> {
public:
    explicit Factory(UINT flags) : flags_(flags) {}

    HRESULT STDMETHODCALLTYPE EnumAdapters(UINT i, IDXGIAdapter **out) override
    {
        if (!out)
            return E_INVALIDARG;
        *out = nullptr;
        if (i != 0)
            return DXGI_ERROR_NOT_FOUND;
        *out = new Adapter(this);
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE EnumAdapters1(UINT i, IDXGIAdapter1 **out) override
    {
        return EnumAdapters(i, reinterpret_cast<IDXGIAdapter **>(out));
    }
    HRESULT STDMETHODCALLTYPE EnumAdapterByLuid(LUID, REFIID riid, void **out) override
    {
        return return_interface(new Adapter(this), riid, out);
    }
    HRESULT STDMETHODCALLTYPE EnumWarpAdapter(REFIID, void **out) override
    {
        if (out) *out = nullptr;
        return DXGI_ERROR_UNSUPPORTED;
    }
    HRESULT STDMETHODCALLTYPE EnumAdapterByGpuPreference(UINT i, DXGI_GPU_PREFERENCE, REFIID riid, void **out) override
    {
        if (!out)
            return E_INVALIDARG;
        *out = nullptr;
        if (i != 0)
            return DXGI_ERROR_NOT_FOUND;
        return return_interface(new Adapter(this), riid, out);
    }
    HRESULT STDMETHODCALLTYPE CheckFeatureSupport(DXGI_FEATURE feature, void *data, UINT size) override
    {
        if (feature == DXGI_FEATURE_PRESENT_ALLOW_TEARING && size == sizeof(BOOL)) {
            *static_cast<BOOL *>(data) = FALSE; /* CAMetalLayer presents are vsynced or not per layer */
            return S_OK;
        }
        return DXGI_ERROR_UNSUPPORTED;
    }
    HRESULT STDMETHODCALLTYPE RegisterAdaptersChangedEvent(HANDLE, DWORD *cookie) override
    {
        if (cookie) *cookie = 1;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE UnregisterAdaptersChangedEvent(DWORD) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE MakeWindowAssociation(HWND w, UINT) override { assoc_ = w; return S_OK; }
    HRESULT STDMETHODCALLTYPE GetWindowAssociation(HWND *w) override { *w = assoc_; return S_OK; }
    WINBOOL STDMETHODCALLTYPE IsCurrent() override { return TRUE; }
    WINBOOL STDMETHODCALLTYPE IsWindowedStereoEnabled() override { return FALSE; }
    UINT STDMETHODCALLTYPE GetCreationFlags() override { return flags_; }

    M4DX_HOOKABLE HRESULT STDMETHODCALLTYPE CreateSwapChainForHwnd(IUnknown *device, HWND hwnd, const DXGI_SWAP_CHAIN_DESC1 *desc,
                                                     const DXGI_SWAP_CHAIN_FULLSCREEN_DESC *fs, IDXGIOutput *restrict_output, IDXGISwapChain1 **out) override
    {
        if (!device || !desc || !out)
            return DXGI_ERROR_INVALID_CALL;
        *out = nullptr;
        ID3D12CommandQueue *queue = nullptr;
        if (FAILED(device->QueryInterface(__uuidof(ID3D12CommandQueue), (void **)&queue))) {
            M4DX_LOG("CreateSwapChainForHwnd: only D3D12 command queues are supported");
            return DXGI_ERROR_INVALID_CALL;
        }
        DXGI_SWAP_CHAIN_DESC1 d = *desc;
        if (!d.Width || !d.Height) {
            RECT rc;
            GetClientRect(hwnd, &rc);
            if (!d.Width) d.Width = rc.right - rc.left;
            if (!d.Height) d.Height = rc.bottom - rc.top;
        }
        HRESULT hr = create(queue, hwnd, d, out);
        queue->Release();
        if (SUCCEEDED(hr) && fs)
            static_cast<SwapChain *>(*out)->set_fullscreen_desc(*fs);
        if (SUCCEEDED(hr) && fs && !fs->Windowed)
            (*out)->SetFullscreenState(TRUE, restrict_output);
        return hr;
    }
    M4DX_HOOKABLE HRESULT STDMETHODCALLTYPE CreateSwapChain(IUnknown *device, DXGI_SWAP_CHAIN_DESC *desc, IDXGISwapChain **out) override
    {
        if (!desc)
            return DXGI_ERROR_INVALID_CALL;
        DXGI_SWAP_CHAIN_DESC1 d = {};
        d.Width = desc->BufferDesc.Width;
        d.Height = desc->BufferDesc.Height;
        d.Format = desc->BufferDesc.Format;
        d.SampleDesc = desc->SampleDesc;
        d.BufferUsage = desc->BufferUsage;
        d.BufferCount = desc->BufferCount;
        d.SwapEffect = desc->SwapEffect;
        d.Flags = desc->Flags;
        DXGI_SWAP_CHAIN_FULLSCREEN_DESC fs = {};
        fs.RefreshRate = desc->BufferDesc.RefreshRate;
        fs.ScanlineOrdering = desc->BufferDesc.ScanlineOrdering;
        fs.Scaling = desc->BufferDesc.Scaling;
        fs.Windowed = desc->Windowed;
        return CreateSwapChainForHwnd(device, desc->OutputWindow, &d, &fs, nullptr, reinterpret_cast<IDXGISwapChain1 **>(out));
    }

protected:
    void *query(REFIID riid) override
    {
        if (riid == __uuidof(IUnknown) || riid == __uuidof(IDXGIObject) || riid == __uuidof(IDXGIFactory) ||
            riid == __uuidof(IDXGIFactory1) || riid == __uuidof(IDXGIFactory2) || riid == __uuidof(IDXGIFactory3) ||
            riid == __uuidof(IDXGIFactory4) || riid == __uuidof(IDXGIFactory5) || riid == __uuidof(IDXGIFactory6) ||
            riid == __uuidof(IDXGIFactory7))
            return static_cast<IDXGIFactory7 *>(this);
        return nullptr;
    }

private:
    HRESULT create(ID3D12CommandQueue *queue, HWND hwnd, const DXGI_SWAP_CHAIN_DESC1 &d, IDXGISwapChain1 **out)
    {
        IM4DXUnixObject *uq = nullptr;
        ID3D12Device *dev = nullptr;
        IM4DXDevice *mdev = nullptr;
        if (FAILED(queue->QueryInterface(__uuidof(IM4DXUnixObject), (void **)&uq)) ||
            FAILED(queue->GetDevice(__uuidof(ID3D12Device), (void **)&dev)) ||
            FAILED(dev->QueryInterface(__uuidof(IM4DXDevice), (void **)&mdev))) {
            if (uq) uq->Release();
            if (dev) dev->Release();
            M4DX_LOG("CreateSwapChainForHwnd: queue is not an M4DX queue");
            return DXGI_ERROR_INVALID_CALL;
        }
        m4dx_swapchain_create_params p = {};
        p.queue = uq->UnixHandle();
        p.hwnd = (uint64_t)(uintptr_t)hwnd;
        p.width = d.Width;
        p.height = d.Height;
        p.dxgi_format = d.Format;
        p.buffer_count = d.BufferCount ? d.BufferCount : 2;
        uq->Release();
        // Stereo (M4DX_STEREO, src/dxgi/stereo_win.cpp): the unix side's drawable follows this DLL's decision.
        // With M4DX_STEREO unset nothing is called.
        static std::atomic<bool> stereo_told{ false };
        if (!stereo_told.exchange(true)) {
            m4dx_stereo_output_params sp;
            if (m4dx_stereo_output(&sp)) call(M4DX_CALL_STEREO_OUTPUT, &sp);
        }
        HRESULT hr = S_OK;
        std::vector<ID3D12Resource *> buffers;
        if (p.buffer_count > M4DX_MAX_BACK_BUFFERS || call(M4DX_CALL_SWAPCHAIN_CREATE, &p)) {
            hr = DXGI_ERROR_INVALID_CALL;
        } else {
            D3D12_RESOURCE_DESC rd = {};
            rd.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
            rd.Width = d.Width;
            rd.Height = d.Height;
            rd.DepthOrArraySize = 1;
            rd.MipLevels = 1;
            rd.Format = d.Format;
            rd.SampleDesc.Count = 1;
            rd.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
            for (uint32_t i = 0; i < p.buffer_count; i++) {
                ID3D12Resource *r = nullptr;
                mdev->WrapTexture(p.back_buffers[i], &rd, &r);
                buffers.push_back(r);
            }
            DXGI_SWAP_CHAIN_DESC1 dd = d;
            dd.BufferCount = p.buffer_count;
            *out = new SwapChain(this, queue, hwnd, dd, p.swapchain, std::move(buffers), mdev);
        }
        mdev->Release();
        dev->Release();
        return hr;
    }

    UINT flags_;
    HWND assoc_ = nullptr;
};

Adapter::Adapter(Factory *f) : factory_(f)
{
    factory_->AddRef();
    m4dx_device_create_params p = {};
    if (!call(M4DX_CALL_DEVICE_CREATE, &p)) {
        std::memcpy(name_, p.name, sizeof(name_));
        memory_ = p.dedicated_video_memory;
        release_handle(p.device);
    }
}
Adapter::~Adapter() { factory_->Release(); }
HRESULT STDMETHODCALLTYPE Adapter::EnumOutputs(UINT i, IDXGIOutput **out)
{
    if (!out)
        return E_INVALIDARG;
    *out = nullptr;
    if (!outputs_enabled())
        return DXGI_ERROR_NOT_FOUND;
    std::vector<HMONITOR> m = monitors();
    if (i >= m.size())
        return DXGI_ERROR_NOT_FOUND;
    *out = new Output(factory_, m[i]);
    return S_OK;
}

Output::Output(Factory *f, HMONITOR m) : factory_(f), monitor_(m) { factory_->AddRef(); }
Output::~Output() { factory_->Release(); }
HRESULT STDMETHODCALLTYPE Output::GetParent(REFIID riid, void **out)
{
    return return_interface(new Adapter(factory_), riid, out);
}
IDXGIOutput *SwapChain::make_output(HMONITOR m) { return new Output(factory_, m); }
HRESULT STDMETHODCALLTYPE Adapter::GetParent(REFIID riid, void **out) { return factory_->QueryInterface(riid, out); }

SwapChain::SwapChain(Factory *f, ID3D12CommandQueue *queue, HWND hwnd, const DXGI_SWAP_CHAIN_DESC1 &desc, uint64_t sc,
                     std::vector<ID3D12Resource *> buffers, IM4DXDevice *device)
    : factory_(f), queue_(queue), hwnd_(hwnd), desc_(desc), sc_(sc), buffers_(std::move(buffers)), device_(device)
{
    factory_->AddRef();
    queue_->AddRef();
    device_->AddRef();
    /* M4DX_FRAME_LATENCY=0: no throttling at all (the old behaviour, for A/B runs). */
    const char *knob = std::getenv("M4DX_FRAME_LATENCY");
    ID3D12Device *dev = nullptr;
    if (!(knob && !std::strcmp(knob, "0")) && SUCCEEDED(queue_->GetDevice(__uuidof(ID3D12Device), (void **)&dev))) {
        dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&frame_fence_);
        dev->Release();
    }
    M4DX_LOG("swapchain: %ux%u, %u buffers, flags %#x, frame latency %s", desc_.Width, desc_.Height, desc_.BufferCount, desc_.Flags,
             !frame_fence_ ? "off (M4DX_FRAME_LATENCY=0)" : (desc_.Flags & DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT) ? "waitable, 1" : "3");
    log_window("created");
    if (frame_fence_ && (desc_.Flags & DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT)) {
        max_latency_ = 1;
        retire_ = Retire::start(frame_fence_);
    }
}
SwapChain::~SwapChain()
{
    if (fullscreen_)
        leave_fullscreen();
    if (retire_)
        retire_->stop();
    if (frame_fence_)
        frame_fence_->Release();
    for (auto *b : buffers_)
        b->Release();
    release_handle(sc_);
    device_->Release();
    queue_->Release();
    factory_->Release();
}
HRESULT STDMETHODCALLTYPE SwapChain::GetParent(REFIID riid, void **out) { return factory_->QueryInterface(riid, out); }

} // namespace m4dx_dxgi_impl
using namespace m4dx_dxgi_impl;

extern "C" HRESULT WINAPI CreateDXGIFactory2(UINT flags, REFIID riid, void **out)
{
    if (!build_handshake()) {
        if (out)
            *out = nullptr;
        return E_FAIL;
    }
    /* A waitable swapchain's thread may still be on its way out after the app released everything: this DLL stays. */
    static const bool pinned = [] {
        HMODULE m;
        return GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_PIN | GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, (LPCWSTR)&CreateDXGIFactory2, &m) != FALSE;
    }();
    (void)pinned;
    return return_interface(new Factory(flags), riid, out);
}
extern "C" HRESULT WINAPI CreateDXGIFactory1(REFIID riid, void **out) { return CreateDXGIFactory2(0, riid, out); }
extern "C" HRESULT WINAPI CreateDXGIFactory(REFIID riid, void **out) { return CreateDXGIFactory2(0, riid, out); }
extern "C" HRESULT WINAPI DXGIGetDebugInterface1(UINT, REFIID, void **out)
{
    if (out) *out = nullptr;
    return E_NOINTERFACE;
}
// The D3D10/D3D11-on-DXGI entry points Wine's d3d10core/d3d11 import from dxgi.dll. M4DX is D3D12-only: they fail
// cleanly instead of being missing. Upstream Wine 11.23 (ARM64 macOS) aborts the process on an unimplemented import
// when a game probes D3D10 after D3D11 (Returnal under FEX, 2026-12-21); CrossOver's builtins never reached it.
extern "C" HRESULT WINAPI DXGID3D10CreateDevice(HMODULE, IDXGIFactory *, IDXGIAdapter *, UINT, const void *, void **device)
{
    if (device) *device = nullptr;
    return DXGI_ERROR_UNSUPPORTED;
}
extern "C" HRESULT WINAPI DXGID3D10CreateLayeredDevice(void *, UINT, const void *, REFIID, void **device)
{
    if (device) *device = nullptr;
    return DXGI_ERROR_UNSUPPORTED;
}
extern "C" SIZE_T WINAPI DXGID3D10GetLayeredDeviceSize(const void *, UINT) { return 0; }
extern "C" HRESULT WINAPI DXGID3D10RegisterLayers(const void *, UINT) { return E_NOTIMPL; }
extern "C" HRESULT WINAPI DXGIDeclareAdapterRemovalSupport(void) { return S_OK; }
