/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * hdrtest: HDR output through DXGI (M4DX_HDR, research/hdr.md).
 * Usage: hdrtest on|off [edr]
 *   on:  run with M4DX_HDR=1. Checks IDXGIOutput6::GetDesc1 (HDR10 description when the screen has EDR
 *        headroom, else the SDR one), CheckColorSpaceSupport / SetColorSpace1 per back buffer format (HDR10 on
 *        R10G10B10A2, scRGB on R16G16B16A16_FLOAT, sRGB everywhere), SetHDRMetaData, and reads the CAMetalLayer
 *        back after each step (M4DX_CALL_SWAPCHAIN_COLORSPACE, op QUERY, on the swapchain's unix handle):
 *        pixel format, colorspace, wantsExtendedDynamicRangeContent, EDRMetadata. Presents a grey-bar pattern at
 *        100/400/1000 nits and the reported peak (PQ code values, or scRGB 1.0 = 80 nits) for FRAMES frames
 *        (default 60) per format, reads the back buffer back exactly, then switches to SDR with SetColorSpace1(G22)
 *        and with ResizeBuffers to R8G8B8A8_UNORM.
 *   off: run without M4DX_HDR. Checks that everything is as before: SDR description, only G22 accepted,
 *        SetHDRMetaData ignored (S_OK), no unix handle on the swapchain.
 *   edr: also require the HDR10 output description (a screen with EDR headroom, e.g. a MacBook Pro XDR display).
 * Prints PASS when every check holds.
 */
#include <windows.h>
#include <d3d12.h>
#include <dxgi1_6.h>
#include <cmath>
#include <cstdarg>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <initializer_list>

#include "m4dx_bridge.h"
#include "m4dx_private.h"

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); return 1; } } while (0)

static int fails;
static void expect(bool ok, const char *fmt, ...)
{
    va_list a;
    va_start(a, fmt);
    std::printf(ok ? "  ok: " : "  MISMATCH: ");
    std::vprintf(fmt, a);
    std::printf("\n");
    va_end(a);
    if (!ok) fails++;
}

static LRESULT CALLBACK wndproc(HWND h, UINT m, WPARAM w, LPARAM l) { return DefWindowProcW(h, m, w, l); }

static void pump()
{
    MSG msg;
    while (PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE)) { TranslateMessage(&msg); DispatchMessageW(&msg); }
}

/* ST 2084 inverse EOTF: nits -> PQ code value in [0, 1]. */
static float pq(float nits)
{
    const double m1 = 0.1593017578125, m2 = 78.84375, c1 = 0.8359375, c2 = 18.8515625, c3 = 18.6875;
    double y = std::pow(nits / 10000.0, m1);
    return (float)std::pow((c1 + c2 * y) / (1 + c3 * y), m2);
}

static float half_to_float(UINT16 h)
{
    UINT32 s = (h >> 15) & 1, e = (h >> 10) & 31, m = h & 1023;
    float v = e == 0 ? std::ldexp((float)m, -24) : e == 31 ? INFINITY : std::ldexp((float)(m | 1024), (int)e - 25);
    return s ? -v : v;
}

/* MTLPixelFormat values the layer reports. */
enum { MTL_BGRA8Unorm = 80, MTL_RGB10A2Unorm = 90, MTL_RGBA16Float = 115 };

struct Layer {
    UINT32 cs, pixel_format, wants_edr, layer_cs, edr_metadata;
};

static bool query_layer(IDXGISwapChain3 *sc, Layer *l)
{
    IM4DXUnixObject *u = nullptr;
    if (FAILED(sc->QueryInterface(__uuidof(IM4DXUnixObject), (void **)&u)))
        return false;
    m4dx_swapchain_colorspace_params p = {};
    p.swapchain = u->UnixHandle();
    p.op = M4DX_COLORSPACE_OP_QUERY;
    u->Release();
    if (m4dx_unix_call(M4DX_CALL_SWAPCHAIN_COLORSPACE, &p))
        return false;
    *l = { p.color_space, p.pixel_format, p.wants_edr, p.layer_cs, p.edr_metadata };
    std::printf("  layer: colour space %u, pixelFormat %u, colorspace %s, wantsEDR %u, EDRMetadata %u\n", p.color_space, p.pixel_format,
                p.layer_cs == M4DX_LAYER_CS_NONE ? "nil" : p.layer_cs == M4DX_LAYER_CS_PQ ? "ITUR_2100_PQ"
                : p.layer_cs == M4DX_LAYER_CS_LINEAR_SRGB ? "ExtendedLinearSRGB" : p.layer_cs == M4DX_LAYER_CS_SRGB ? "SRGB" : "other",
                p.wants_edr, p.edr_metadata);
    return true;
}

struct Ctx {
    ID3D12Device *dev;
    ID3D12CommandQueue *queue;
    IDXGIFactory4 *factory;
    HWND hwnd;
    float peak_nits;
};

static const UINT W = 640, H = 360, BARS = 4;
static const float SDR_BARS[BARS] = { 0.25f, 0.5f, 0.75f, 1.0f };

/* Presents `frames` frames of grey bars (values[i] in bar i), waits for the GPU, and checks the centre texel of
 * each bar in the last back buffer, read back exactly through a readback buffer. */
static void present_bars(Ctx &c, IDXGISwapChain3 *sc, DXGI_FORMAT fmt, const float *values, int frames)
{
    ID3D12CommandAllocator *a; ID3D12GraphicsCommandList *l; ID3D12DescriptorHeap *h; ID3D12Fence *f;
    c.dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&a);
    c.dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, a, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&l);
    l->Close();
    D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1, D3D12_DESCRIPTOR_HEAP_FLAG_NONE, 0 };
    c.dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&h);
    c.dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&f);
    const UINT bpp = fmt == DXGI_FORMAT_R16G16B16A16_FLOAT ? 8 : 4, pitch = (W * bpp + 255) & ~255u;
    D3D12_HEAP_PROPERTIES hp = { D3D12_HEAP_TYPE_READBACK };
    D3D12_RESOURCE_DESC bd = {};
    bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = (UINT64)pitch * H; bd.Height = 1; bd.DepthOrArraySize = 1; bd.MipLevels = 1;
    bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    ID3D12Resource *rb = nullptr;
    c.dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &bd, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&rb);
    HRESULT present_hr = S_OK;
    for (int i = 0; i < frames; i++) {
        ID3D12Resource *bb;
        sc->GetBuffer(sc->GetCurrentBackBufferIndex(), __uuidof(ID3D12Resource), (void **)&bb);
        D3D12_CPU_DESCRIPTOR_HANDLE rtv = h->GetCPUDescriptorHandleForHeapStart();
        c.dev->CreateRenderTargetView(bb, nullptr, rtv);
        a->Reset(); l->Reset(a, nullptr);
        D3D12_RESOURCE_BARRIER b = {};
        b.Transition = { bb, 0, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET };
        l->ResourceBarrier(1, &b);
        for (UINT k = 0; k < BARS; k++) {
            const float col[4] = { values[k], values[k], values[k], 1 };
            D3D12_RECT r = { (LONG)(k * W / BARS), 0, (LONG)((k + 1) * W / BARS), (LONG)H };
            l->ClearRenderTargetView(rtv, col, 1, &r);
        }
        bool last = i == frames - 1;
        if (last) {
            b.Transition.StateBefore = D3D12_RESOURCE_STATE_RENDER_TARGET; b.Transition.StateAfter = D3D12_RESOURCE_STATE_COPY_SOURCE;
            l->ResourceBarrier(1, &b);
            D3D12_TEXTURE_COPY_LOCATION src = {}, dst = {};
            src.pResource = bb; src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
            dst.pResource = rb; dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
            dst.PlacedFootprint.Footprint = { fmt, W, H, 1, pitch };
            l->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);
            b.Transition.StateBefore = D3D12_RESOURCE_STATE_COPY_SOURCE; b.Transition.StateAfter = D3D12_RESOURCE_STATE_PRESENT;
        } else {
            b.Transition.StateBefore = D3D12_RESOURCE_STATE_RENDER_TARGET; b.Transition.StateAfter = D3D12_RESOURCE_STATE_PRESENT;
        }
        l->ResourceBarrier(1, &b);
        l->Close();
        c.queue->ExecuteCommandLists(1, (ID3D12CommandList **)&l);
        HRESULT hr = sc->Present(1, 0);
        if (hr != S_OK) present_hr = hr;
        c.queue->Signal(f, i + 1);
        HANDLE e = CreateEventW(nullptr, FALSE, FALSE, nullptr);
        f->SetEventOnCompletion(i + 1, e); WaitForSingleObject(e, 5000); CloseHandle(e);
        bb->Release();
        pump();
    }
    expect(present_hr == S_OK, "%d presents returned S_OK (last error %#lx)", frames, (unsigned long)present_hr);
    void *m = nullptr;
    D3D12_RANGE range = { 0, (SIZE_T)bd.Width };
    if (rb && SUCCEEDED(rb->Map(0, &range, &m))) {
        for (UINT k = 0; k < BARS; k++) {
            const BYTE *px = (const BYTE *)m + (H / 2) * pitch + (k * W / BARS + W / BARS / 2) * bpp;
            if (fmt == DXGI_FORMAT_R16G16B16A16_FLOAT) {
                UINT16 r16; std::memcpy(&r16, px, 2);
                float got = half_to_float(r16);
                expect(std::fabs(got - values[k]) <= values[k] * 0.001f + 1e-3f, "bar %u: back buffer red %.4f, cleared %.4f", k, got, values[k]);
            } else {
                UINT32 v; std::memcpy(&v, px, 4);
                UINT got = v & 1023, want = (UINT)std::lround(values[k] * 1023.0f);
                expect(got == want, "bar %u: back buffer red %u/1023, cleared %u/1023 (PQ %.4f)", k, got, want, values[k]);
            }
        }
        rb->Unmap(0, nullptr);
    } else {
        expect(false, "readback map");
    }
    if (rb) rb->Release();
    f->Release(); h->Release(); l->Release(); a->Release();
}

static IDXGISwapChain3 *make_swapchain(Ctx &c, DXGI_FORMAT fmt)
{
    DXGI_SWAP_CHAIN_DESC1 sd = {};
    sd.Width = W; sd.Height = H; sd.Format = fmt; sd.SampleDesc.Count = 1;
    sd.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT; sd.BufferCount = 2; sd.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
    IDXGISwapChain1 *sc1 = nullptr;
    if (FAILED(c.factory->CreateSwapChainForHwnd(c.queue, c.hwnd, &sd, nullptr, nullptr, &sc1)))
        return nullptr;
    IDXGISwapChain3 *sc = nullptr;
    sc1->QueryInterface(__uuidof(IDXGISwapChain3), (void **)&sc);
    sc1->Release();
    return sc;
}

static const DXGI_COLOR_SPACE_TYPE G22 = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, PQ = DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
                                   SCRGB = DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709;

/* The HDR10 metadata UE4 sends for a 1000-nit ST 2084 output (BT.2020 primaries, D65). */
static DXGI_HDR_METADATA_HDR10 hdr10_1000()
{
    DXGI_HDR_METADATA_HDR10 m = {};
    m.RedPrimary[0] = 35400; m.RedPrimary[1] = 14600;     /* 0.708, 0.292 in 0.00002 units */
    m.GreenPrimary[0] = 8500; m.GreenPrimary[1] = 39850;  /* 0.170, 0.797 */
    m.BluePrimary[0] = 6550; m.BluePrimary[1] = 2300;     /* 0.131, 0.046 */
    m.WhitePoint[0] = 15635; m.WhitePoint[1] = 16450;     /* 0.3127, 0.3290 */
    m.MaxMasteringLuminance = 1000;
    m.MinMasteringLuminance = 10;                         /* 0.001 nits */
    m.MaxContentLightLevel = 1000;
    m.MaxFrameAverageLightLevel = 400;
    return m;
}

/* One HDR format: support matrix, SetColorSpace1 + metadata, layer state, present, back to SDR. */
static void run_format(Ctx &c, DXGI_FORMAT fmt, bool on, int frames)
{
    bool tenbit = fmt == DXGI_FORMAT_R10G10B10A2_UNORM;
    DXGI_COLOR_SPACE_TYPE mine = tenbit ? PQ : SCRGB;
    std::printf("swapchain %s:\n", tenbit ? "R10G10B10A2_UNORM" : "R16G16B16A16_FLOAT");
    IDXGISwapChain3 *sc = make_swapchain(c, fmt);
    expect(sc != nullptr, "CreateSwapChainForHwnd");
    if (!sc) return;
    struct { DXGI_COLOR_SPACE_TYPE cs; const char *name; } all[] = { { G22, "G22_NONE_P709" }, { PQ, "G2084_NONE_P2020" }, { SCRGB, "G10_NONE_P709" } };
    for (auto &x : all) {
        UINT support = 0xdead;
        HRESULT hr = sc->CheckColorSpaceSupport(x.cs, &support);
        bool want = x.cs == G22 || (on && x.cs == mine);
        expect(hr == S_OK && (support == DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT) == want, "CheckColorSpaceSupport(%s) = %#x (want %s)", x.name,
               support, want ? "PRESENT" : "0");
    }
    for (auto &x : all) {
        if (x.cs == G22 || x.cs == mine) continue;
        HRESULT hr = sc->SetColorSpace1(x.cs);
        expect(hr == E_INVALIDARG, "SetColorSpace1(%s) on this format = %#lx (want E_INVALIDARG)", x.name, (unsigned long)hr);
    }
    IDXGISwapChain4 *sc4 = nullptr;
    sc->QueryInterface(__uuidof(IDXGISwapChain4), (void **)&sc4);
    DXGI_HDR_METADATA_HDR10 md = hdr10_1000();
    Layer l = {};
    if (!on) {
        HRESULT hr = sc->SetColorSpace1(mine);
        expect(hr == E_INVALIDARG, "M4DX_HDR off: SetColorSpace1(HDR) = %#lx (want E_INVALIDARG)", (unsigned long)hr);
        expect(sc->SetColorSpace1(G22) == S_OK, "M4DX_HDR off: SetColorSpace1(G22) = S_OK");
        expect(sc4 && sc4->SetHDRMetaData(DXGI_HDR_METADATA_TYPE_HDR10, sizeof(md), &md) == S_OK, "M4DX_HDR off: SetHDRMetaData = S_OK (ignored)");
        IUnknown *u = nullptr;
        expect(sc->QueryInterface(__uuidof(IM4DXUnixObject), (void **)&u) == E_NOINTERFACE, "M4DX_HDR off: no unix handle on the swapchain");
        if (u) u->Release();
        present_bars(c, sc, fmt, SDR_BARS, frames / 2);
        if (sc4) sc4->Release();
        sc->Release();
        return;
    }
    /* SDR, as without M4DX_HDR: no EDR, and the colorspace CAMetalLayer picks for the format itself. */
    const UINT32 sdr_cs = tenbit ? M4DX_LAYER_CS_SRGB : M4DX_LAYER_CS_LINEAR_SRGB;
    expect(query_layer(sc, &l) && l.wants_edr == 0 && l.layer_cs == sdr_cs && l.edr_metadata == 0 &&
           l.pixel_format == (tenbit ? MTL_RGB10A2Unorm : MTL_RGBA16Float),
           "new swapchain: SDR layer (as without M4DX_HDR: no EDR, CAMetalLayer's %s), drawable format of the back buffer",
           tenbit ? "sRGB" : "extended linear sRGB");
    expect(sc->SetColorSpace1(mine) == S_OK, "SetColorSpace1(%s) = S_OK", tenbit ? "G2084_NONE_P2020" : "G10_NONE_P709");
    expect(sc4 && sc4->SetHDRMetaData(DXGI_HDR_METADATA_TYPE_HDR10, sizeof(md), &md) == S_OK, "SetHDRMetaData(HDR10, 1000 nits) = S_OK");
    expect(sc4 && sc4->SetHDRMetaData(DXGI_HDR_METADATA_TYPE_HDR10, sizeof(md) - 1, &md) == E_INVALIDARG, "SetHDRMetaData(HDR10, short size) = E_INVALIDARG");
    expect(query_layer(sc, &l) && l.cs == (UINT32)mine && l.wants_edr == 1 &&
           l.layer_cs == (tenbit ? M4DX_LAYER_CS_PQ : M4DX_LAYER_CS_LINEAR_SRGB) &&
           l.pixel_format == (tenbit ? MTL_RGB10A2Unorm : MTL_RGBA16Float) && l.edr_metadata == (tenbit ? 1u : 0u),
           "HDR layer: %s, wantsEDR, %s", tenbit ? "RGB10A2Unorm + ITUR_2100_PQ" : "RGBA16Float + ExtendedLinearSRGB",
           tenbit ? "EDRMetadata from the HDR10 metadata" : "no EDRMetadata (HDR10 metadata applies to PQ only)");
    float v[BARS];
    const float nits[BARS] = { 100, 400, 1000, c.peak_nits > 0 ? c.peak_nits : 1600 };
    for (UINT k = 0; k < BARS; k++)
        v[k] = tenbit ? pq(nits[k]) : nits[k] / 80.0f;
    std::printf("  presenting %d frames: %.0f/%.0f/%.0f/%.0f nits\n", frames, nits[0], nits[1], nits[2], nits[3]);
    present_bars(c, sc, fmt, v, frames);
    if (tenbit) {
        expect(sc4 && sc4->SetHDRMetaData(DXGI_HDR_METADATA_TYPE_NONE, 0, nullptr) == S_OK, "SetHDRMetaData(NONE) = S_OK");
        expect(query_layer(sc, &l) && l.wants_edr == 1 && l.layer_cs == M4DX_LAYER_CS_PQ && l.edr_metadata == 0, "metadata cleared, still PQ");
        sc4->SetHDRMetaData(DXGI_HDR_METADATA_TYPE_HDR10, sizeof(md), &md);
    }
    /* Back to SDR with SetColorSpace1(G22). */
    expect(sc->SetColorSpace1(G22) == S_OK, "SetColorSpace1(G22_NONE_P709) = S_OK");
    expect(query_layer(sc, &l) && l.cs == (UINT32)G22 && l.wants_edr == 0 && l.layer_cs == sdr_cs && l.edr_metadata == 0,
           "SDR again: the format's default colorspace, no EDR, no metadata");
    present_bars(c, sc, fmt, SDR_BARS, frames / 4);
    /* Back to HDR, then ResizeBuffers to 8-bit: SDR. */
    expect(sc->SetColorSpace1(mine) == S_OK, "SetColorSpace1(HDR) again = S_OK");
    expect(query_layer(sc, &l) && l.wants_edr == 1, "HDR again");
    HRESULT hr = sc->ResizeBuffers(0, W, H, DXGI_FORMAT_R8G8B8A8_UNORM, 0);
    expect(hr == S_OK, "ResizeBuffers(R8G8B8A8_UNORM) = %#lx", (unsigned long)hr);
    expect(query_layer(sc, &l) && l.cs == (UINT32)G22 && l.wants_edr == 0 && l.layer_cs == M4DX_LAYER_CS_SRGB && l.edr_metadata == 0 &&
           l.pixel_format == MTL_BGRA8Unorm, "after ResizeBuffers to 8-bit: SDR (sRGB, no EDR), BGRA8Unorm drawable");
    UINT support = 0xdead;
    sc->CheckColorSpaceSupport(mine, &support);
    expect(support == 0, "8-bit: CheckColorSpaceSupport(HDR) = %#x (want 0)", support);
    expect(sc->SetColorSpace1(mine) == E_INVALIDARG, "8-bit: SetColorSpace1(HDR) = E_INVALIDARG");
    /* And back to the HDR format: still SDR until SetColorSpace1. */
    hr = sc->ResizeBuffers(0, W, H, fmt, 0);
    expect(hr == S_OK && query_layer(sc, &l) && l.wants_edr == 0 && l.layer_cs == sdr_cs &&
           l.pixel_format == (tenbit ? MTL_RGB10A2Unorm : MTL_RGBA16Float),
           "ResizeBuffers back to the HDR format: SDR with the format's default colorspace until SetColorSpace1");
    if (sc4) sc4->Release();
    sc->Release();
}

int main(int argc, char **argv)
{
    bool on = argc > 1 && !std::strcmp(argv[1], "on"), need_edr = argc > 2 && !std::strcmp(argv[2], "edr");
    const char *fe = std::getenv("FRAMES");
    int frames = fe ? std::atoi(fe) : 60;
    if (frames < 4) frames = 4;
    const char *env = std::getenv("M4DX_HDR");
    bool env_on = env && !std::strcmp(env, "1");
    if (env_on != on) {
        std::printf("FAIL: hdrtest %s needs M4DX_HDR %s\n", on ? "on" : "off", on ? "=1" : "unset");
        return 1;
    }

    WNDCLASSW wc = {};
    wc.lpfnWndProc = wndproc;
    wc.hInstance = GetModuleHandleW(nullptr);
    wc.lpszClassName = L"m4dx_hdr";
    RegisterClassW(&wc);
    RECT r = { 0, 0, (LONG)W, (LONG)H };
    AdjustWindowRect(&r, WS_OVERLAPPEDWINDOW, FALSE);
    HWND hwnd = CreateWindowW(L"m4dx_hdr", L"M4DX HDR test", WS_OVERLAPPEDWINDOW | WS_VISIBLE, 100, 100, r.right - r.left, r.bottom - r.top,
                              nullptr, nullptr, wc.hInstance, nullptr);
    if (!hwnd) { std::printf("FAIL: CreateWindow\n"); return 1; }
    pump();

    Ctx c = {};
    c.hwnd = hwnd;
    CHECK(CreateDXGIFactory2(0, __uuidof(IDXGIFactory4), (void **)&c.factory));
    IDXGIAdapter1 *adapter; CHECK(c.factory->EnumAdapters1(0, &adapter));
    CHECK(D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&c.dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    CHECK(c.dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&c.queue));

    /* The output: HDR10 description on an EDR screen with M4DX_HDR=1, the SDR one otherwise. */
    IDXGIOutput *o = nullptr;
    CHECK(adapter->EnumOutputs(0, &o));
    IDXGIOutput6 *o6 = nullptr;
    CHECK(o->QueryInterface(__uuidof(IDXGIOutput6), (void **)&o6));
    DXGI_OUTPUT_DESC1 d = {};
    CHECK(o6->GetDesc1(&d));
    bool hdr = d.ColorSpace == PQ;
    std::printf("output 0 GetDesc1: colour space %u (%s), %u bits, luminance %.4f..%.1f nits (full frame %.1f), R %.4f,%.4f G %.4f,%.4f B %.4f,%.4f W %.4f,%.4f\n",
                d.ColorSpace, hdr ? "HDR10" : d.ColorSpace == G22 ? "SDR" : "?", d.BitsPerColor, d.MinLuminance, d.MaxLuminance, d.MaxFullFrameLuminance,
                d.RedPrimary[0], d.RedPrimary[1], d.GreenPrimary[0], d.GreenPrimary[1], d.BluePrimary[0], d.BluePrimary[1], d.WhitePoint[0], d.WhitePoint[1]);
    if (!on || !hdr) {
        expect(d.ColorSpace == G22 && d.BitsPerColor == 8 && d.MaxLuminance == 270.0f && d.MinLuminance == 0.5f && d.RedPrimary[0] == 0.640f,
               "SDR description (G22_NONE_P709, 8 bits, 270 nits, BT.709)");
        if (on)
            std::printf("  (no EDR headroom on this screen: HDR10 not reported)\n");
    } else {
        expect(d.BitsPerColor == 10, "HDR10: 10 bits per colour");
        expect(d.MaxLuminance >= 100.0f && d.MaxFullFrameLuminance > 0 && d.MaxFullFrameLuminance <= d.MaxLuminance && d.MinLuminance < 1.0f,
               "HDR10: plausible luminance range");
        bool prim_ok = true;
        for (float v : { d.RedPrimary[0], d.RedPrimary[1], d.GreenPrimary[0], d.GreenPrimary[1], d.BluePrimary[0], d.BluePrimary[1] })
            prim_ok &= v > 0.0f && v < 1.0f;
        prim_ok &= std::fabs(d.WhitePoint[0] - 0.3127f) < 0.02f && std::fabs(d.WhitePoint[1] - 0.3290f) < 0.02f;
        prim_ok &= d.RedPrimary[0] > d.GreenPrimary[0] && d.GreenPrimary[1] > d.RedPrimary[1] && d.BluePrimary[1] < 0.2f;
        expect(prim_ok, "HDR10: plausible primaries and a D65-ish white");
        c.peak_nits = d.MaxLuminance;
    }
    if (need_edr)
        expect(on && hdr, "the screen has EDR headroom (asked with 'edr')");
    o6->Release();
    o->Release();

    run_format(c, DXGI_FORMAT_R10G10B10A2_UNORM, on, frames);
    run_format(c, DXGI_FORMAT_R16G16B16A16_FLOAT, on, frames);

    /* An 8-bit swapchain: G22 only, with or without M4DX_HDR. */
    std::printf("swapchain R8G8B8A8_UNORM:\n");
    IDXGISwapChain3 *sc = make_swapchain(c, DXGI_FORMAT_R8G8B8A8_UNORM);
    expect(sc != nullptr, "CreateSwapChainForHwnd");
    if (sc) {
        UINT s1 = 0xdead, s2 = 0xdead, s3 = 0xdead;
        sc->CheckColorSpaceSupport(G22, &s1);
        sc->CheckColorSpaceSupport(PQ, &s2);
        sc->CheckColorSpaceSupport(SCRGB, &s3);
        expect(s1 == DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT && s2 == 0 && s3 == 0, "CheckColorSpaceSupport G22/PQ/scRGB = %#x/%#x/%#x", s1, s2, s3);
        expect(sc->SetColorSpace1(G22) == S_OK && sc->SetColorSpace1(PQ) == E_INVALIDARG && sc->SetColorSpace1(SCRGB) == E_INVALIDARG,
               "SetColorSpace1: G22 only");
        sc->Release();
    }

    c.queue->Release();
    c.dev->Release();
    adapter->Release();
    c.factory->Release();
    DestroyWindow(hwnd);
    pump();
    if (fails) {
        std::printf("FAIL: %d checks\n", fails);
        return 1;
    }
    std::printf("PASS\n");
    return 0;
}
