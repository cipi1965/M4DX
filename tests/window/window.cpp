/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * windowtest: what a game sees of its window, the outputs and the swapchain (#289, #296).
 * Usage: windowtest [aware|unaware] [popup|caption] [fs]
 *   aware/unaware: SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2) or none (default unaware);
 *   popup: WS_POPUP at the screen size (UE "windowed fullscreen"); caption: WS_OVERLAPPEDWINDOW 800x600;
 *   fs: SetFullscreenState(TRUE) + ResizeTarget + ResizeBuffers(0, 0) like a game's exclusive fullscreen.
 * Prints the metrics, the DXGI outputs and modes, and the swapchain size after each step. Checks:
 *   - the adapter has at least one output whose desktop rect is the primary monitor's;
 *   - a 0x0 swapchain and ResizeBuffers(0, 0) take the client rect;
 *   - with fs: GetFullscreenState says TRUE, the window covers the monitor and the buffers follow it, and
 *     SetFullscreenState(FALSE) gives the window back its old rect.
 */
#include <windows.h>
#include <dxgi1_6.h>
#include <d3d12.h>
#include <cstdio>
#include <cstring>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = %#lx\n", #x, (unsigned long)hr_); return 1; } } while (0)

static int fails;
static void expect(bool ok, const char *what)
{
    if (!ok) { std::printf("  MISMATCH: %s\n", what); fails++; }
}

static void pump()
{
    MSG msg;
    for (int i = 0; i < 20; i++) {
        while (PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE)) { TranslateMessage(&msg); DispatchMessageW(&msg); }
        Sleep(10);
    }
}

static RECT client(HWND h) { RECT r; GetClientRect(h, &r); return r; }

static void show(const char *step, HWND hwnd, IDXGISwapChain1 *sc)
{
    pump();
    RECT c = client(hwnd), w;
    GetWindowRect(hwnd, &w);
    DXGI_SWAP_CHAIN_DESC1 d = {};
    if (sc) sc->GetDesc1(&d);
    BOOL fs = FALSE;
    if (sc) sc->GetFullscreenState(&fs, nullptr);
    std::printf("%-22s client %ldx%ld window (%ld,%ld)-(%ld,%ld) swapchain %ux%u fullscreen %d style %#lx\n", step, c.right, c.bottom,
                w.left, w.top, w.right, w.bottom, d.Width, d.Height, fs, (unsigned long)GetWindowLongW(hwnd, GWL_STYLE));
}

static void present(ID3D12Device *dev, ID3D12CommandQueue *q, IDXGISwapChain3 *sc, int frames)
{
    ID3D12CommandAllocator *a; ID3D12GraphicsCommandList *l; ID3D12DescriptorHeap *h; ID3D12Fence *f;
    dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&a);
    dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, a, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&l);
    l->Close();
    D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1, D3D12_DESCRIPTOR_HEAP_FLAG_NONE, 0 };
    dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&h);
    dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&f);
    for (int i = 0; i < frames; i++) {
        ID3D12Resource *bb;
        sc->GetBuffer(sc->GetCurrentBackBufferIndex(), __uuidof(ID3D12Resource), (void **)&bb);
        D3D12_CPU_DESCRIPTOR_HANDLE rtv = h->GetCPUDescriptorHandleForHeapStart();
        dev->CreateRenderTargetView(bb, nullptr, rtv);
        a->Reset(); l->Reset(a, nullptr);
        D3D12_RESOURCE_BARRIER b = {};
        b.Transition = { bb, 0, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET };
        l->ResourceBarrier(1, &b);
        const float c[4] = { 0.1f, 0.3f + 0.01f * (i % 32), 0.6f, 1 };
        l->ClearRenderTargetView(rtv, c, 0, nullptr);
        b.Transition.StateBefore = D3D12_RESOURCE_STATE_RENDER_TARGET; b.Transition.StateAfter = D3D12_RESOURCE_STATE_PRESENT;
        l->ResourceBarrier(1, &b);
        l->Close();
        q->ExecuteCommandLists(1, (ID3D12CommandList **)&l);
        sc->Present(1, 0);
        q->Signal(f, i + 1);
        HANDLE e = CreateEventW(nullptr, FALSE, FALSE, nullptr);
        f->SetEventOnCompletion(i + 1, e); WaitForSingleObject(e, 5000); CloseHandle(e);
        bb->Release();
        MSG msg;
        while (PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE)) { TranslateMessage(&msg); DispatchMessageW(&msg); }
    }
    f->Release(); h->Release(); l->Release(); a->Release();
}

static LRESULT CALLBACK wndproc(HWND h, UINT m, WPARAM w, LPARAM l) { return DefWindowProcW(h, m, w, l); }

int main(int argc, char **argv)
{
    bool aware = false, popup = false, fsmode = false;
    for (int i = 1; i < argc; i++) {
        if (!std::strcmp(argv[i], "aware")) aware = true;
        if (!std::strcmp(argv[i], "popup")) popup = true;
        if (!std::strcmp(argv[i], "fs")) fsmode = true;
    }
    if (aware) {
        typedef BOOL(WINAPI * SetCtx)(HANDLE);
        auto set = (SetCtx)GetProcAddress(GetModuleHandleW(L"user32.dll"), "SetProcessDpiAwarenessContext");
        std::printf("SetProcessDpiAwarenessContext(PMv2): %d\n", set ? set((HANDLE)-4) : -1);
    }
    int sw = GetSystemMetrics(SM_CXSCREEN), sh = GetSystemMetrics(SM_CYSCREEN);
    HDC dc = GetDC(nullptr);
    std::printf("screen %dx%d, LOGPIXELSX %d\n", sw, sh, GetDeviceCaps(dc, LOGPIXELSX));
    ReleaseDC(nullptr, dc);
    MONITORINFO mi = { sizeof(mi) };
    HMONITOR mon = MonitorFromPoint({ 0, 0 }, MONITOR_DEFAULTTOPRIMARY);
    GetMonitorInfoW(mon, &mi);
    std::printf("primary monitor (%ld,%ld)-(%ld,%ld) work (%ld,%ld)-(%ld,%ld)\n", mi.rcMonitor.left, mi.rcMonitor.top, mi.rcMonitor.right,
                mi.rcMonitor.bottom, mi.rcWork.left, mi.rcWork.top, mi.rcWork.right, mi.rcWork.bottom);

    IDXGIFactory4 *factory; CHECK(CreateDXGIFactory2(0, __uuidof(IDXGIFactory4), (void **)&factory));
    IDXGIAdapter1 *adapter; CHECK(factory->EnumAdapters1(0, &adapter));
    int outputs = 0;
    for (UINT i = 0;; i++) {
        IDXGIOutput *o = nullptr;
        if (adapter->EnumOutputs(i, &o) != S_OK) break;
        outputs++;
        DXGI_OUTPUT_DESC od; o->GetDesc(&od);
        std::printf("output %u: %ls (%ld,%ld)-(%ld,%ld) attached %d monitor %s\n", i, od.DeviceName, od.DesktopCoordinates.left,
                    od.DesktopCoordinates.top, od.DesktopCoordinates.right, od.DesktopCoordinates.bottom, od.AttachedToDesktop,
                    od.Monitor == mon ? "primary" : "other");
        if (i == 0) expect(EqualRect(&od.DesktopCoordinates, &mi.rcMonitor), "output 0 desktop rect == primary monitor rect");
        UINT n = 0;
        HRESULT hr = o->GetDisplayModeList(DXGI_FORMAT_R8G8B8A8_UNORM, 0, &n, nullptr);
        std::printf("  GetDisplayModeList: %#lx, %u modes\n", (unsigned long)hr, n);
        if (SUCCEEDED(hr) && n) {
            DXGI_MODE_DESC *m = new DXGI_MODE_DESC[n];
            o->GetDisplayModeList(DXGI_FORMAT_R8G8B8A8_UNORM, 0, &n, m);
            for (UINT k = 0; k < n; k++)
                std::printf("    %ux%u @ %u/%u scaling %d\n", m[k].Width, m[k].Height, m[k].RefreshRate.Numerator, m[k].RefreshRate.Denominator, m[k].Scaling);
            // Each output lists its own desktop size, not the primary monitor's.
            int ow = od.DesktopCoordinates.right - od.DesktopCoordinates.left, oh = od.DesktopCoordinates.bottom - od.DesktopCoordinates.top;
            bool has = false;
            for (UINT k = 0; k < n; k++) has |= (int)m[k].Width == ow && (int)m[k].Height == oh;
            expect(has, "mode list has the desktop size");
            DXGI_MODE_DESC want = {}, got = {};
            want.Width = 640; want.Height = 480; want.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
            hr = o->FindClosestMatchingMode(&want, &got, nullptr);
            std::printf("  FindClosestMatchingMode(640x480): %#lx -> %ux%u\n", (unsigned long)hr, got.Width, got.Height);
            delete[] m;
        }
        o->Release();
    }
    expect(outputs > 0, "at least one output");

    WNDCLASSW wc = {}; wc.lpfnWndProc = wndproc; wc.hInstance = GetModuleHandleW(nullptr); wc.lpszClassName = L"m4dx_windowtest";
    wc.hCursor = LoadCursor(nullptr, IDC_ARROW);
    RegisterClassW(&wc);
    HWND hwnd = popup ? CreateWindowW(wc.lpszClassName, L"M4DX windowtest", WS_POPUP | WS_VISIBLE, 0, 0, sw, sh, nullptr, nullptr, wc.hInstance, nullptr)
                      : CreateWindowW(wc.lpszClassName, L"M4DX windowtest", WS_OVERLAPPEDWINDOW | WS_VISIBLE, 100, 100, 800, 600, nullptr, nullptr, wc.hInstance, nullptr);
    if (!hwnd) { std::printf("FAIL: CreateWindow\n"); return 1; }
    show("window", hwnd, nullptr);

    ID3D12Device *dev; CHECK(D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));
    DXGI_SWAP_CHAIN_DESC1 sd = {};
    sd.Format = DXGI_FORMAT_R8G8B8A8_UNORM; sd.SampleDesc.Count = 1; sd.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    sd.BufferCount = 3; sd.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD; sd.Flags = DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH;
    IDXGISwapChain1 *sc1; CHECK(factory->CreateSwapChainForHwnd(queue, hwnd, &sd, nullptr, nullptr, &sc1));
    IDXGISwapChain3 *sc; CHECK(sc1->QueryInterface(__uuidof(IDXGISwapChain3), (void **)&sc));
    show("swapchain 0x0", hwnd, sc1);
    RECT c = client(hwnd); DXGI_SWAP_CHAIN_DESC1 d; sc1->GetDesc1(&d);
    expect(d.Width == (UINT)c.right && d.Height == (UINT)c.bottom, "0x0 swapchain == client rect");
    present(dev, queue, sc, 30);
    IDXGIOutput *co = nullptr;
    HRESULT hr = sc1->GetContainingOutput(&co);
    std::printf("GetContainingOutput: %#lx\n", (unsigned long)hr);
    expect(SUCCEEDED(hr) && co, "GetContainingOutput succeeds");

    {
        /* Windowed ResizeTarget resizes the window's client area (DXGI and Wine's dxgi). */
        RECT before; GetWindowRect(hwnd, &before);
        DXGI_MODE_DESC md = {}; md.Width = 640; md.Height = 480; md.Format = sd.Format;
        hr = sc1->ResizeTarget(&md);
        std::printf("windowed ResizeTarget(640x480): %#lx\n", (unsigned long)hr);
        show("after ResizeTarget", hwnd, sc1);
        RECT c2 = client(hwnd);
        expect(c2.right == 640 && c2.bottom == 480, "windowed ResizeTarget sets the client size");
        SetWindowPos(hwnd, nullptr, before.left, before.top, before.right - before.left, before.bottom - before.top, SWP_NOZORDER | SWP_NOACTIVATE);
        CHECK(sc1->ResizeBuffers(0, 0, 0, DXGI_FORMAT_UNKNOWN, sd.Flags));
        show("restored", hwnd, sc1);
    }
    if (fsmode) {
        RECT before; GetWindowRect(hwnd, &before);
        hr = sc1->SetFullscreenState(TRUE, nullptr);
        std::printf("SetFullscreenState(TRUE): %#lx\n", (unsigned long)hr);
        show("after SetFullscreen", hwnd, sc1);
        DXGI_MODE_DESC md = {}; md.Width = sw; md.Height = sh; md.Format = sd.Format;
        hr = sc1->ResizeTarget(&md);
        std::printf("ResizeTarget(%dx%d): %#lx\n", sw, sh, (unsigned long)hr);
        show("after ResizeTarget", hwnd, sc1);
        CHECK(sc1->ResizeBuffers(0, 0, 0, DXGI_FORMAT_UNKNOWN, sd.Flags));
        show("after ResizeBuffers", hwnd, sc1);
        BOOL fs = FALSE; sc1->GetFullscreenState(&fs, nullptr);
        expect(fs, "GetFullscreenState TRUE");
        RECT w; GetWindowRect(hwnd, &w);
        expect(EqualRect(&w, &mi.rcMonitor), "fullscreen window covers the monitor");
        sc1->GetDesc1(&d);
        expect((int)d.Width == sw && (int)d.Height == sh, "fullscreen buffers == monitor size");
        present(dev, queue, sc, 30);
        CHECK(sc1->SetFullscreenState(FALSE, nullptr));
        CHECK(sc1->ResizeBuffers(0, 0, 0, DXGI_FORMAT_UNKNOWN, sd.Flags));
        show("after windowed", hwnd, sc1);
        GetWindowRect(hwnd, &w);
        expect(EqualRect(&w, &before), "windowed again: window rect restored");
        sc1->GetFullscreenState(&fs, nullptr);
        expect(!fs, "GetFullscreenState FALSE");
        present(dev, queue, sc, 10);
    }
    if (co) co->Release();
    sc->Release(); sc1->Release();
    queue->Release(); dev->Release(); adapter->Release(); factory->Release();
    DestroyWindow(hwnd);
    std::printf(fails ? "FAIL: %d mismatches\n" : "PASS\n", fails);
    return fails ? 1 : 0;
}
