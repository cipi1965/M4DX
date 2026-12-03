/* SPDX-License-Identifier: LGPL-2.1-or-later */
/*
 * P1 exit test: D3D12 clear + present in a window.
 * Clears the back buffer (cycling colours) for 120 frames, presents each, then clears to a
 * known colour, waits for the GPU and reads a pixel back through the M4DX bridge.
 * Exit code 0 = pixel matches.
 */
#include <windows.h>
#include <d3d12.h>
#include <dxgi1_4.h>
#include <cmath>
#include <cstdio>

#include "m4dx_bridge.h"
#include "m4dx_private.h"

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); return 1; } } while (0)

static LRESULT CALLBACK wndproc(HWND h, UINT m, WPARAM w, LPARAM l) { return DefWindowProcW(h, m, w, l); }

int main()
{
    const UINT W = 640, H = 400, N = 2;
    WNDCLASSW wc = {};
    wc.lpfnWndProc = wndproc;
    wc.hInstance = GetModuleHandleW(nullptr);
    wc.lpszClassName = L"m4dx_clear";
    RegisterClassW(&wc);
    RECT r = { 0, 0, (LONG)W, (LONG)H };
    AdjustWindowRect(&r, WS_OVERLAPPEDWINDOW, FALSE);
    HWND hwnd = CreateWindowW(L"m4dx_clear", L"M4DX clear test", WS_OVERLAPPEDWINDOW | WS_VISIBLE, 100, 100,
                              r.right - r.left, r.bottom - r.top, nullptr, nullptr, wc.hInstance, nullptr);
    if (!hwnd) { std::printf("FAIL: CreateWindow\n"); return 1; }

    IDXGIFactory4 *factory; CHECK(CreateDXGIFactory2(0, __uuidof(IDXGIFactory4), (void **)&factory));
    IDXGIAdapter1 *adapter; CHECK(factory->EnumAdapters1(0, &adapter));
    DXGI_ADAPTER_DESC1 ad; adapter->GetDesc1(&ad);
    std::printf("adapter: %ls, %llu MB\n", ad.Description, (unsigned long long)(ad.DedicatedVideoMemory >> 20));

    ID3D12Device *dev; CHECK(D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    DXGI_SWAP_CHAIN_DESC1 sd = {};
    sd.Width = W; sd.Height = H; sd.Format = DXGI_FORMAT_R8G8B8A8_UNORM; sd.SampleDesc.Count = 1;
    sd.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT; sd.BufferCount = N; sd.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
    IDXGISwapChain1 *sc1; CHECK(factory->CreateSwapChainForHwnd(queue, hwnd, &sd, nullptr, nullptr, &sc1));
    IDXGISwapChain3 *sc; CHECK(sc1->QueryInterface(__uuidof(IDXGISwapChain3), (void **)&sc));

    D3D12_DESCRIPTOR_HEAP_DESC hd = {}; hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; hd.NumDescriptors = N;
    ID3D12DescriptorHeap *heap; CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&heap));
    UINT inc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    D3D12_CPU_DESCRIPTOR_HANDLE base = heap->GetCPUDescriptorHandleForHeapStart();
    ID3D12Resource *bb[N];
    for (UINT i = 0; i < N; i++) {
        CHECK(sc->GetBuffer(i, __uuidof(ID3D12Resource), (void **)&bb[i]));
        D3D12_CPU_DESCRIPTOR_HANDLE h = { base.ptr + i * inc };
        dev->CreateRenderTargetView(bb[i], nullptr, h);
    }

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    list->Close();
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    UINT64 fv = 0;

    const float final_color[4] = { 0.25f, 0.5f, 0.75f, 1.0f };
    const int FRAMES = 120;
    UINT last = 0;
    for (int f = 0; f <= FRAMES; f++) {
        MSG msg;
        while (PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE)) { TranslateMessage(&msg); DispatchMessageW(&msg); }
        UINT idx = sc->GetCurrentBackBufferIndex();
        last = idx;
        float t = f / 30.0f;
        float c[4] = { 0.5f + 0.5f * std::sin(t), 0.5f + 0.5f * std::sin(t + 2.1f), 0.5f + 0.5f * std::sin(t + 4.2f), 1.0f };
        const float *color = f == FRAMES ? final_color : c;

        alloc->Reset();
        list->Reset(alloc, nullptr);
        D3D12_RESOURCE_BARRIER b = {};
        b.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
        b.Transition.pResource = bb[idx];
        b.Transition.Subresource = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;
        b.Transition.StateBefore = D3D12_RESOURCE_STATE_PRESENT;
        b.Transition.StateAfter = D3D12_RESOURCE_STATE_RENDER_TARGET;
        list->ResourceBarrier(1, &b);
        D3D12_CPU_DESCRIPTOR_HANDLE h = { base.ptr + idx * inc };
        list->ClearRenderTargetView(h, color, 0, nullptr);
        b.Transition.StateBefore = D3D12_RESOURCE_STATE_RENDER_TARGET;
        b.Transition.StateAfter = D3D12_RESOURCE_STATE_PRESENT;
        list->ResourceBarrier(1, &b);
        CHECK(list->Close());
        ID3D12CommandList *lists[] = { list };
        queue->ExecuteCommandLists(1, lists);
        CHECK(sc->Present(1, 0));
        CHECK(queue->Signal(fence, ++fv));
        CHECK(fence->SetEventOnCompletion(fv, ev));
        if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: fence timeout at frame %d\n", f); return 1; }
    }

    /* Read back the last cleared back buffer through the bridge's test hook. */
    IM4DXUnixObject *u; CHECK(bb[last]->QueryInterface(__uuidof(IM4DXUnixObject), (void **)&u));
    m4dx_debug_read_pixel_params p = {};
    p.texture = u->UnixHandle(); p.x = W / 2; p.y = H / 2;
    LONG st = m4dx_unix_call(M4DX_CALL_DEBUG_READ_PIXEL, &p);
    u->Release();
    int want[4] = { 64, 128, 191, 255 };
    bool ok = st == 0;
    for (int i = 0; i < 4; i++) ok = ok && std::abs((int)p.rgba[i] - want[i]) <= 2;
    std::printf("presented %d frames; pixel (%u,%u) = %u %u %u %u, expected ~%d %d %d %d: %s\n", FRAMES + 1, p.x, p.y,
                p.rgba[0], p.rgba[1], p.rgba[2], p.rgba[3], want[0], want[1], want[2], want[3], ok ? "PASS" : "FAIL");
    Sleep(1500); /* leave the final frame on screen for a screenshot */
    return ok ? 0 : 1;
}
