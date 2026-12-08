/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * RENDER_TARGET|UNORDERED_ACCESS texture moving between RT and UAV states, per subresource and whole
 * (M4DX_RT_COMPRESS's twin path when run with M4DX_RT_COMPRESS=3, src/unix/src/rtc.rs; plain D3D12 otherwise).
 * A 64x64 RGBA8 texture with 2 mips and 2 array slices: every subresource is cleared red as a render target;
 * subresource 3 (mip 1, slice 1) alone goes RT -> UAV, gets a UAV clear of its left half to green, goes back to
 * RT and gets an RTV rect clear of its bottom-right quarter to blue; then the whole texture goes RT -> UAV, mip 0
 * slice 0 gets a UAV clear of its top half to green, and it goes UAV -> COPY_SOURCE. Each subresource is read back.
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdint>
#include <cstdio>
#include <cstring>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); return 1; } } while (0)

static D3D12_RESOURCE_BARRIER transition(ID3D12Resource *r, UINT sub, D3D12_RESOURCE_STATES a, D3D12_RESOURCE_STATES b)
{
    D3D12_RESOURCE_BARRIER br = {};
    br.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
    br.Transition = { r, sub, a, b };
    return br;
}

int main()
{
    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC d = {}; d.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; d.Width = 64; d.Height = 64; d.DepthOrArraySize = 2;
    d.MipLevels = 2; d.Format = DXGI_FORMAT_R8G8B8A8_UNORM; d.SampleDesc.Count = 1;
    d.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    ID3D12Resource *t; CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr, __uuidof(ID3D12Resource), (void **)&t));
    D3D12_HEAP_PROPERTIES rp = {}; rp.Type = D3D12_HEAP_TYPE_READBACK;
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = 4 * 64 * 256; bd.Height = 1; bd.DepthOrArraySize = 1;
    bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    ID3D12Resource *rb; CHECK(dev->CreateCommittedResource(&rp, D3D12_HEAP_FLAG_NONE, &bd, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&rb));

    D3D12_DESCRIPTOR_HEAP_DESC rh = {}; rh.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; rh.NumDescriptors = 4;
    ID3D12DescriptorHeap *rtvs; CHECK(dev->CreateDescriptorHeap(&rh, __uuidof(ID3D12DescriptorHeap), (void **)&rtvs));
    UINT rinc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    auto rtv = [&](UINT sub) { D3D12_CPU_DESCRIPTOR_HANDLE h = rtvs->GetCPUDescriptorHandleForHeapStart(); h.ptr += sub * rinc; return h; };
    for (UINT sub = 0; sub < 4; sub++) {
        D3D12_RENDER_TARGET_VIEW_DESC v = {}; v.Format = d.Format; v.ViewDimension = D3D12_RTV_DIMENSION_TEXTURE2DARRAY;
        v.Texture2DArray.MipSlice = sub % 2; v.Texture2DArray.FirstArraySlice = sub / 2; v.Texture2DArray.ArraySize = 1;
        dev->CreateRenderTargetView(t, &v, rtv(sub));
    }
    /* UAVs of mip 1 slice 1 (index 0) and mip 0 slice 0 (index 1), in a shader-visible and a CPU heap. */
    D3D12_DESCRIPTOR_HEAP_DESC uh = {}; uh.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV; uh.NumDescriptors = 2;
    ID3D12DescriptorHeap *cpu; CHECK(dev->CreateDescriptorHeap(&uh, __uuidof(ID3D12DescriptorHeap), (void **)&cpu));
    uh.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    ID3D12DescriptorHeap *gpu; CHECK(dev->CreateDescriptorHeap(&uh, __uuidof(ID3D12DescriptorHeap), (void **)&gpu));
    UINT uinc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_CPU_DESCRIPTOR_HANDLE c[2], g[2]; D3D12_GPU_DESCRIPTOR_HANDLE gg[2];
    for (UINT i = 0; i < 2; i++) {
        c[i] = cpu->GetCPUDescriptorHandleForHeapStart(); c[i].ptr += i * uinc;
        g[i] = gpu->GetCPUDescriptorHandleForHeapStart(); g[i].ptr += i * uinc;
        gg[i] = gpu->GetGPUDescriptorHandleForHeapStart(); gg[i].ptr += i * uinc;
        D3D12_UNORDERED_ACCESS_VIEW_DESC v = {}; v.Format = d.Format; v.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2DARRAY;
        v.Texture2DArray.MipSlice = i ? 0 : 1; v.Texture2DArray.FirstArraySlice = i ? 0 : 1; v.Texture2DArray.ArraySize = 1;
        dev->CreateUnorderedAccessView(t, nullptr, &v, c[i]);
        dev->CreateUnorderedAccessView(t, nullptr, &v, g[i]);
    }

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    list->SetDescriptorHeaps(1, &gpu);
    const float red[4] = { 1, 0, 0, 1 }, green[4] = { 0, 1, 0, 1 }, blue[4] = { 0, 0, 1, 1 };
    for (UINT sub = 0; sub < 4; sub++)
        list->ClearRenderTargetView(rtv(sub), red, 0, nullptr);
    D3D12_RESOURCE_BARRIER br = transition(t, 3, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    list->ResourceBarrier(1, &br);
    const D3D12_RECT left = { 0, 0, 16, 32 }, quarter = { 16, 16, 32, 32 }, top = { 0, 0, 64, 32 };
    list->ClearUnorderedAccessViewFloat(gg[0], c[0], t, green, 1, &left);
    br = transition(t, 3, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_RENDER_TARGET);
    list->ResourceBarrier(1, &br);
    list->ClearRenderTargetView(rtv(3), blue, 1, &quarter);
    br = transition(t, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    list->ResourceBarrier(1, &br);
    list->ClearUnorderedAccessViewFloat(gg[1], c[1], t, green, 1, &top);
    br = transition(t, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
    list->ResourceBarrier(1, &br);
    for (UINT sub = 0; sub < 4; sub++) {
        D3D12_TEXTURE_COPY_LOCATION src = {}, dst = {};
        src.pResource = t; src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX; src.SubresourceIndex = sub;
        dst.pResource = rb; dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
        UINT w = 64 >> (sub % 2);
        dst.PlacedFootprint.Offset = sub * 64 * 256;
        dst.PlacedFootprint.Footprint = { d.Format, w, w, 1, 256 };
        list->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);
    }
    CHECK(list->Close());
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    queue->Signal(fence, 1);
    fence->SetEventOnCompletion(1, ev);
    if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: timeout\n"); return 1; }

    uint8_t *m; CHECK(rb->Map(0, nullptr, (void **)&m));
    UINT bad = 0;
    auto in = [](int x, int y, const D3D12_RECT &r) { return x >= r.left && x < r.right && y >= r.top && y < r.bottom; };
    for (UINT sub = 0; sub < 4; sub++) {
        int w = 64 >> (sub % 2);
        for (int y = 0; y < w; y++)
            for (int x = 0; x < w; x++) {
                uint32_t R = 0xff0000ffu, G = 0xff00ff00u, B = 0xffff0000u, want = R;
                if (sub == 0 && in(x, y, top)) want = G;
                if (sub == 3) want = in(x, y, quarter) ? B : in(x, y, left) ? G : R;
                uint32_t got; std::memcpy(&got, m + sub * 64 * 256 + y * 256 + x * 4, 4);
                if (got != want && bad++ < 6) std::printf("  subresource %u texel %d,%d = %08x, expected %08x\n", sub, x, y, got, want);
            }
    }
    rb->Unmap(0, nullptr);
    std::printf("RT+UAV state round trips: %u texels wrong\n%s\n", bad, bad ? "FAIL" : "PASS");
    return bad ? 1 : 0;
}
