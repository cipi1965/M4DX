/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * ClearRenderTargetView / ClearDepthStencilView with rects. A 64x64 RGBA8 target is cleared to
 * red, then two rects to green and blue (one partly outside the target); a 64x64 D32_FLOAT target
 * is cleared to 1.0, then one rect to 0.25 and one to -1 (clamped to 0). Both are copied to a readback buffer and checked texel by texel.
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdint>
#include <cstdio>
#include <cstring>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); return 1; } } while (0)

static ID3D12Resource *texture(ID3D12Device *dev, DXGI_FORMAT f, D3D12_RESOURCE_FLAGS flags, D3D12_RESOURCE_STATES state)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC d = {}; d.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; d.Width = 64; d.Height = 64; d.DepthOrArraySize = 1;
    d.MipLevels = 1; d.Format = f; d.SampleDesc.Count = 1; d.Flags = flags;
    ID3D12Resource *r = nullptr;
    dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, state, nullptr, __uuidof(ID3D12Resource), (void **)&r);
    return r;
}

static bool inside(int x, int y, const D3D12_RECT &r) { return x >= r.left && x < r.right && y >= r.top && y < r.bottom; }

int main()
{
    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));
    ID3D12Resource *rt = texture(dev, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_STATE_RENDER_TARGET);
    ID3D12Resource *ds = texture(dev, DXGI_FORMAT_D32_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, D3D12_RESOURCE_STATE_DEPTH_WRITE);
    if (!rt || !ds) { std::printf("FAIL: texture creation\n"); return 1; }
    D3D12_HEAP_PROPERTIES rp = {}; rp.Type = D3D12_HEAP_TYPE_READBACK;
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = 2 * 64 * 256; bd.Height = 1; bd.DepthOrArraySize = 1;
    bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    ID3D12Resource *rb; CHECK(dev->CreateCommittedResource(&rp, D3D12_HEAP_FLAG_NONE, &bd, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&rb));

    D3D12_DESCRIPTOR_HEAP_DESC rh = {}; rh.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; rh.NumDescriptors = 1;
    ID3D12DescriptorHeap *rtvs; CHECK(dev->CreateDescriptorHeap(&rh, __uuidof(ID3D12DescriptorHeap), (void **)&rtvs));
    D3D12_DESCRIPTOR_HEAP_DESC dh = {}; dh.Type = D3D12_DESCRIPTOR_HEAP_TYPE_DSV; dh.NumDescriptors = 1;
    ID3D12DescriptorHeap *dsvs; CHECK(dev->CreateDescriptorHeap(&dh, __uuidof(ID3D12DescriptorHeap), (void **)&dsvs));
    dev->CreateRenderTargetView(rt, nullptr, rtvs->GetCPUDescriptorHandleForHeapStart());
    dev->CreateDepthStencilView(ds, nullptr, dsvs->GetCPUDescriptorHandleForHeapStart());

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    const float red[4] = { 1, 0, 0, 1 }, green[4] = { 0, 1, 0, 1 }, blue[4] = { 0, 0, 1, 1 };
    const D3D12_RECT g = { 8, 8, 24, 24 }, b[2] = { { 40, 40, 80, 80 }, { 0, 56, 8, 64 } }, z = { 16, 16, 48, 48 }, far_rect = { 0, 0, 8, 8 };
    list->ClearRenderTargetView(rtvs->GetCPUDescriptorHandleForHeapStart(), red, 0, nullptr);
    list->ClearRenderTargetView(rtvs->GetCPUDescriptorHandleForHeapStart(), green, 1, &g);
    list->ClearRenderTargetView(rtvs->GetCPUDescriptorHandleForHeapStart(), blue, 2, b);
    list->ClearDepthStencilView(dsvs->GetCPUDescriptorHandleForHeapStart(), D3D12_CLEAR_FLAG_DEPTH, 1.0f, 0, 0, nullptr);
    list->ClearDepthStencilView(dsvs->GetCPUDescriptorHandleForHeapStart(), D3D12_CLEAR_FLAG_DEPTH, 0.25f, 0, 1, &z);
    list->ClearDepthStencilView(dsvs->GetCPUDescriptorHandleForHeapStart(), D3D12_CLEAR_FLAG_DEPTH, -1.0f, 0, 1, &far_rect); /* clamped to 0 */
    D3D12_RESOURCE_BARRIER br[2] = {};
    br[0].Transition = { rt, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE };
    br[1].Transition = { ds, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, D3D12_RESOURCE_STATE_DEPTH_WRITE, D3D12_RESOURCE_STATE_COPY_SOURCE };
    list->ResourceBarrier(2, br);
    D3D12_TEXTURE_COPY_LOCATION src = {}, dst = {};
    src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
    dst.pResource = rb; dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
    dst.PlacedFootprint.Footprint = { DXGI_FORMAT_R8G8B8A8_UNORM, 64, 64, 1, 256 };
    src.pResource = rt;
    list->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);
    dst.PlacedFootprint.Offset = 64 * 256;
    dst.PlacedFootprint.Footprint.Format = DXGI_FORMAT_R32_FLOAT;
    src.pResource = ds;
    list->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);
    CHECK(list->Close());
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    queue->Signal(fence, 1);
    fence->SetEventOnCompletion(1, ev);
    if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: timeout\n"); return 1; }

    uint8_t *m; CHECK(rb->Map(0, nullptr, (void **)&m));
    UINT bad_c = 0, bad_d = 0;
    for (int y = 0; y < 64; y++)
        for (int x = 0; x < 64; x++) {
            uint32_t want = inside(x, y, b[0]) || inside(x, y, b[1]) ? 0xffff0000u : inside(x, y, g) ? 0xff00ff00u : 0xff0000ffu;
            uint32_t got; std::memcpy(&got, m + y * 256 + x * 4, 4);
            if (got != want && bad_c++ < 4) std::printf("  colour %d,%d = %08x, expected %08x\n", x, y, got, want);
            float d; std::memcpy(&d, m + 64 * 256 + y * 256 + x * 4, 4);
            float wd = inside(x, y, far_rect) ? 0.0f : inside(x, y, z) ? 0.25f : 1.0f;
            if (d != wd && bad_d++ < 4) std::printf("  depth %d,%d = %g, expected %g\n", x, y, d, wd);
        }
    rb->Unmap(0, nullptr);
    std::printf("rect clears: %u colour and %u depth texels wrong\n%s\n", bad_c, bad_d, bad_c || bad_d ? "FAIL" : "PASS");
    return bad_c || bad_d ? 1 : 0;
}
