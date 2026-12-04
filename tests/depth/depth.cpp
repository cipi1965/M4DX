/* SPDX-License-Identifier: LGPL-2.1-or-later */
/*
 * P2 test: depth. D32_FLOAT depth buffer, ClearDepthStencilView(1.0), PSO with depth LESS + write.
 * Three overlapping triangles drawn near-first (z 0.2 green, z 0.8 red, z 0.5 blue); the pixel
 * probes check that the nearest one wins everywhere. Reuses the triangle test's shaders.
 * Usage: depthtest.exe <dir with triangle_vs.dxil / triangle_ps.dxil>
 */
#include <windows.h>
#include <d3d12.h>
#include <dxgi1_4.h>
#include <cstdio>
#include <cstdlib>
#include <string>
#include <vector>

#include "m4dx_bridge.h"
#include "m4dx_private.h"

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); return 1; } } while (0)

static LRESULT CALLBACK wndproc(HWND h, UINT m, WPARAM w, LPARAM l) { return DefWindowProcW(h, m, w, l); }

static std::vector<char> read_file(const std::string &p)
{
    std::vector<char> v;
    if (FILE *f = std::fopen(p.c_str(), "rb")) {
        char b[4096]; size_t n;
        while ((n = std::fread(b, 1, sizeof(b), f)) > 0) v.insert(v.end(), b, b + n);
        std::fclose(f);
    }
    return v;
}

static bool read_pixel(ID3D12Resource *res, UINT x, UINT y, uint8_t out[4])
{
    IM4DXUnixObject *u;
    if (FAILED(res->QueryInterface(__uuidof(IM4DXUnixObject), (void **)&u)))
        return false;
    m4dx_debug_read_pixel_params p = {};
    p.texture = u->UnixHandle(); p.x = x; p.y = y;
    LONG st = m4dx_unix_call(M4DX_CALL_DEBUG_READ_PIXEL, &p);
    u->Release();
    std::memcpy(out, p.rgba, 4);
    return st == 0;
}

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    auto vs = read_file(dir + "/triangle_vs.dxil"), ps = read_file(dir + "/triangle_ps.dxil");
    if (vs.empty() || ps.empty()) { std::printf("FAIL: cannot read DXIL from %s\n", dir.c_str()); return 1; }

    const UINT W = 640, H = 480, N = 2;
    WNDCLASSW wc = {}; wc.lpfnWndProc = wndproc; wc.hInstance = GetModuleHandleW(nullptr); wc.lpszClassName = L"m4dx_depth";
    RegisterClassW(&wc);
    RECT r = { 0, 0, (LONG)W, (LONG)H };
    AdjustWindowRect(&r, WS_OVERLAPPEDWINDOW, FALSE);
    HWND hwnd = CreateWindowW(L"m4dx_depth", L"M4DX depth test", WS_OVERLAPPEDWINDOW | WS_VISIBLE, 120, 120,
                              r.right - r.left, r.bottom - r.top, nullptr, nullptr, wc.hInstance, nullptr);

    IDXGIFactory4 *factory; CHECK(CreateDXGIFactory2(0, __uuidof(IDXGIFactory4), (void **)&factory));
    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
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
        dev->CreateRenderTargetView(bb[i], nullptr, { base.ptr + i * inc });
    }

    /* Depth buffer + DSV. */
    D3D12_HEAP_PROPERTIES dp = {}; dp.Type = D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC dd = {};
    dd.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; dd.Width = W; dd.Height = H; dd.DepthOrArraySize = 1; dd.MipLevels = 1;
    dd.Format = DXGI_FORMAT_D32_FLOAT; dd.SampleDesc.Count = 1; dd.Flags = D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
    D3D12_CLEAR_VALUE cv = {}; cv.Format = DXGI_FORMAT_D32_FLOAT; cv.DepthStencil.Depth = 1.0f;
    ID3D12Resource *depth; CHECK(dev->CreateCommittedResource(&dp, D3D12_HEAP_FLAG_NONE, &dd, D3D12_RESOURCE_STATE_DEPTH_WRITE, &cv, __uuidof(ID3D12Resource), (void **)&depth));
    D3D12_DESCRIPTOR_HEAP_DESC dhd = {}; dhd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_DSV; dhd.NumDescriptors = 1;
    ID3D12DescriptorHeap *dsv_heap; CHECK(dev->CreateDescriptorHeap(&dhd, __uuidof(ID3D12DescriptorHeap), (void **)&dsv_heap));
    D3D12_CPU_DESCRIPTOR_HANDLE dsv = dsv_heap->GetCPUDescriptorHandleForHeapStart();
    dev->CreateDepthStencilView(depth, nullptr, dsv);

    /* Empty root signature with the input-assembler flag, exactly as HelloTriangle builds it. */
    D3D12_ROOT_SIGNATURE_DESC rsd = {}; rsd.Flags = D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT;
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeRootSignature(&rsd, D3D_ROOT_SIGNATURE_VERSION_1_0, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));

    D3D12_INPUT_ELEMENT_DESC layout[] = {
        { "POSITION", 0, DXGI_FORMAT_R32G32B32_FLOAT, 0, 0, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
        { "COLOR", 0, DXGI_FORMAT_R32G32B32A32_FLOAT, 0, 12, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0 },
    };
    D3D12_GRAPHICS_PIPELINE_STATE_DESC pd = {};
    pd.InputLayout = { layout, 2 };
    pd.pRootSignature = rs;
    pd.VS = { vs.data(), vs.size() };
    pd.PS = { ps.data(), ps.size() };
    pd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
    pd.RasterizerState.CullMode = D3D12_CULL_MODE_BACK;
    pd.RasterizerState.DepthClipEnable = TRUE;
    pd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
    pd.SampleMask = UINT_MAX;
    pd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
    pd.NumRenderTargets = 1;
    pd.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
    pd.SampleDesc.Count = 1;
    pd.DSVFormat = DXGI_FORMAT_D32_FLOAT;
    pd.DepthStencilState.DepthEnable = TRUE;
    pd.DepthStencilState.DepthWriteMask = D3D12_DEPTH_WRITE_MASK_ALL;
    pd.DepthStencilState.DepthFunc = D3D12_COMPARISON_FUNC_LESS;
    ID3D12PipelineState *pso; CHECK(dev->CreateGraphicsPipelineState(&pd, __uuidof(ID3D12PipelineState), (void **)&pso));

    struct V { float x, y, z, r, g, b, a; };
    const float aspect = (float)W / H;
    (void)aspect;
    /* Near green triangle (z 0.2) drawn first, then a far red one (z 0.8) over the same area, then a
     * blue one at z 0.5 offset to the right: depth LESS keeps green in the middle, blue wins over red
     * on the right. */
    V tri[] = {
        { -0.5f, -0.5f, 0.2f, 0, 1, 0, 1 }, { 0.0f, 0.5f, 0.2f, 0, 1, 0, 1 }, { 0.5f, -0.5f, 0.2f, 0, 1, 0, 1 },
        { -0.6f, -0.6f, 0.8f, 1, 0, 0, 1 }, { 0.0f, 0.6f, 0.8f, 1, 0, 0, 1 }, { 0.6f, -0.6f, 0.8f, 1, 0, 0, 1 },
        { -0.1f, -0.6f, 0.5f, 0, 0, 1, 1 }, { 0.4f, 0.6f, 0.5f, 0, 0, 1, 1 }, { 0.9f, -0.6f, 0.5f, 0, 0, 1, 1 },
    };
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_UPLOAD;
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = sizeof(tri); bd.Height = 1;
    bd.DepthOrArraySize = 1; bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    ID3D12Resource *vb; CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &bd, D3D12_RESOURCE_STATE_GENERIC_READ, nullptr, __uuidof(ID3D12Resource), (void **)&vb));
    void *mapped; CHECK(vb->Map(0, nullptr, &mapped));
    std::memcpy(mapped, tri, sizeof(tri));
    vb->Unmap(0, nullptr);
    D3D12_VERTEX_BUFFER_VIEW vbv = { vb->GetGPUVirtualAddress(), sizeof(tri), sizeof(V) };

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, pso, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    list->Close();
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    UINT64 fv = 0;
    const float clear[4] = { 0.0f, 0.2f, 0.4f, 1.0f };
    D3D12_VIEWPORT vp = { 0, 0, (float)W, (float)H, 0, 1 };
    D3D12_RECT sr = { 0, 0, (LONG)W, (LONG)H };
    UINT last = 0;
    for (int f = 0; f < 60; f++) {
        MSG msg;
        while (PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE)) { TranslateMessage(&msg); DispatchMessageW(&msg); }
        UINT idx = last = sc->GetCurrentBackBufferIndex();
        alloc->Reset();
        list->Reset(alloc, pso);
        list->SetGraphicsRootSignature(rs);
        list->RSSetViewports(1, &vp);
        list->RSSetScissorRects(1, &sr);
        D3D12_RESOURCE_BARRIER b = {};
        b.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
        b.Transition.pResource = bb[idx];
        b.Transition.Subresource = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;
        b.Transition.StateBefore = D3D12_RESOURCE_STATE_PRESENT;
        b.Transition.StateAfter = D3D12_RESOURCE_STATE_RENDER_TARGET;
        list->ResourceBarrier(1, &b);
        D3D12_CPU_DESCRIPTOR_HANDLE rtv = { base.ptr + idx * inc };
        list->OMSetRenderTargets(1, &rtv, FALSE, &dsv);
        list->ClearRenderTargetView(rtv, clear, 0, nullptr);
        list->ClearDepthStencilView(dsv, D3D12_CLEAR_FLAG_DEPTH, 1.0f, 0, 0, nullptr);
        list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        list->IASetVertexBuffers(0, 1, &vbv);
        list->DrawInstanced(9, 1, 0, 0);
        b.Transition.StateBefore = D3D12_RESOURCE_STATE_RENDER_TARGET;
        b.Transition.StateAfter = D3D12_RESOURCE_STATE_PRESENT;
        list->ResourceBarrier(1, &b);
        CHECK(list->Close());
        ID3D12CommandList *lists[] = { list };
        queue->ExecuteCommandLists(1, lists);
        CHECK(sc->Present(1, 0));
        CHECK(queue->Signal(fence, ++fv));
        CHECK(fence->SetEventOnCompletion(fv, ev));
        if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: fence timeout\n"); return 1; }
    }

    /* Pixel probes: centre (320,260) is green/red/blue overlap -> green; (440,300) is red+blue -> blue;
     * (130,330) is only red (outside green and blue); (5,5) background. */
    struct Probe { UINT x, y; int r, g, b; const char *what; } probes[] = {
        { 320, 260, 0, 255, 0, "near green over far red and mid blue" },
        { 470, 330, 0, 0, 255, "mid blue over far red" },
        { 150, 380, 255, 0, 0, "far red alone" },
        { 5, 5, 0, 51, 102, "background" },
    };
    auto within = [](int a, int b, int t) { return std::abs(a - b) <= t; };
    bool all = true;
    for (auto &p : probes) {
        uint8_t px[4] = {};
        bool ok = read_pixel(bb[last], p.x, p.y, px) && within(px[0], p.r, 2) && within(px[1], p.g, 2) && within(px[2], p.b, 2);
        std::printf("(%u,%u) = %u %u %u (expect %d %d %d, %s): %s\n", p.x, p.y, px[0], px[1], px[2], p.r, p.g, p.b, p.what, ok ? "ok" : "BAD");
        all = all && ok;
    }
    std::printf("%s\n", all ? "PASS" : "FAIL");
    Sleep(1000);
    return all ? 0 : 1;
}
