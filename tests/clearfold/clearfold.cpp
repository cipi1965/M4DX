/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Full-view clears that M4DX_CLEAR_FOLD batches or hands from one command list to the next
 * (research/clear_fold.md); every case is checked texel by texel through a readback buffer.
 * A: a 6-slice RGBA8 array cleared red through an RTV of all slices (one ExecuteCommandLists call), then
 *    slices 1-4 green through an RTV of those (layered clear from a base slice > 0); slices 0 and 5 stay red.
 * B: three colour targets of one size and different formats, a D32 depth buffer of that size and an RGBA8
 *    target of another size, cleared in one list (one batched pass, plus a pass of its own).
 * D: as A with a 16x16x6 3D texture (W slices 0-5 red, then 1-4 green through an RTV of FirstWSlice 1, WSize 4).
 * C: three lists in one call: the first clears T1 and T2, the second clears T2 again (the later clear wins)
 *    and an RGBA8 target to another colour, the third copies all three out.
 * Exit code 0 = every texel as expected.
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdint>
#include <cstdio>
#include <cstring>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); return 1; } } while (0)

static ID3D12Device *dev;

static ID3D12Resource *texture(UINT w, UINT slices, DXGI_FORMAT f, bool depth, bool vol = false)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC d = {}; d.Dimension = vol ? D3D12_RESOURCE_DIMENSION_TEXTURE3D : D3D12_RESOURCE_DIMENSION_TEXTURE2D; d.Width = w; d.Height = w; d.DepthOrArraySize = (UINT16)slices;
    d.MipLevels = 1; d.Format = f; d.SampleDesc.Count = 1;
    d.Flags = depth ? D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL : D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    ID3D12Resource *r = nullptr;
    dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, depth ? D3D12_RESOURCE_STATE_DEPTH_WRITE : D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr,
                                 __uuidof(ID3D12Resource), (void **)&r);
    return r;
}

static ID3D12DescriptorHeap *rtvs, *dsvs;
static UINT rtv_inc;
static D3D12_CPU_DESCRIPTOR_HANDLE rtv(UINT i) { D3D12_CPU_DESCRIPTOR_HANDLE h = rtvs->GetCPUDescriptorHandleForHeapStart(); h.ptr += i * rtv_inc; return h; }

static void to_copy(ID3D12GraphicsCommandList *l, ID3D12Resource *r, bool depth)
{
    D3D12_RESOURCE_BARRIER b = {};
    b.Transition = { r, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, depth ? D3D12_RESOURCE_STATE_DEPTH_WRITE : D3D12_RESOURCE_STATE_RENDER_TARGET,
                     D3D12_RESOURCE_STATE_COPY_SOURCE };
    l->ResourceBarrier(1, &b);
}

// Copies subresource `sub` (w x w, `bpp` bytes per texel) to readback slot `slot` (4096 bytes, row pitch 256).
static ID3D12Resource *rb;
static void copy_out(ID3D12GraphicsCommandList *l, ID3D12Resource *r, UINT sub, DXGI_FORMAT f, UINT w, UINT slot, int z = -1)
{
    D3D12_TEXTURE_COPY_LOCATION src = {}, dst = {};
    src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX; src.pResource = r; src.SubresourceIndex = sub;
    dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT; dst.pResource = rb;
    dst.PlacedFootprint.Offset = slot * 4096;
    dst.PlacedFootprint.Footprint = { f, w, w, 1, 256 };
    D3D12_BOX box = { 0, 0, (UINT)z, w, w, (UINT)z + 1 };
    l->CopyTextureRegion(&dst, 0, 0, 0, &src, z >= 0 ? &box : nullptr);
}

static UINT bad;
static void expect(const uint8_t *m, UINT slot, UINT w, UINT bpp, const void *want, const char *what)
{
    UINT n = 0;
    for (UINT y = 0; y < w; y++)
        for (UINT x = 0; x < w; x++)
            if (std::memcmp(m + slot * 4096 + y * 256 + x * bpp, want, bpp) != 0 && n++ == 0) {
                uint32_t got = 0; std::memcpy(&got, m + slot * 4096 + y * 256 + x * bpp, bpp < 4 ? bpp : 4);
                std::printf("  %s: texel %u,%u wrong (first 4 bytes %08x)\n", what, x, y, got);
            }
    bad += n;
}

int main()
{
    CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));
    D3D12_HEAP_PROPERTIES rp = {}; rp.Type = D3D12_HEAP_TYPE_READBACK;
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = 24 * 4096; bd.Height = 1; bd.DepthOrArraySize = 1;
    bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    CHECK(dev->CreateCommittedResource(&rp, D3D12_HEAP_FLAG_NONE, &bd, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&rb));
    D3D12_DESCRIPTOR_HEAP_DESC rh = {}; rh.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; rh.NumDescriptors = 16;
    CHECK(dev->CreateDescriptorHeap(&rh, __uuidof(ID3D12DescriptorHeap), (void **)&rtvs));
    rtv_inc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    D3D12_DESCRIPTOR_HEAP_DESC dh = {}; dh.Type = D3D12_DESCRIPTOR_HEAP_TYPE_DSV; dh.NumDescriptors = 1;
    CHECK(dev->CreateDescriptorHeap(&dh, __uuidof(ID3D12DescriptorHeap), (void **)&dsvs));

    ID3D12Resource *arr = texture(16, 6, DXGI_FORMAT_R8G8B8A8_UNORM, false);
    ID3D12Resource *t1 = texture(16, 1, DXGI_FORMAT_R8G8B8A8_UNORM, false);
    ID3D12Resource *t2 = texture(16, 1, DXGI_FORMAT_R16G16B16A16_FLOAT, false);
    ID3D12Resource *t3 = texture(16, 1, DXGI_FORMAT_R32_FLOAT, false);
    ID3D12Resource *ds = texture(16, 1, DXGI_FORMAT_D32_FLOAT, true);
    ID3D12Resource *t4 = texture(8, 1, DXGI_FORMAT_R8G8B8A8_UNORM, false);
    ID3D12Resource *c1 = texture(16, 1, DXGI_FORMAT_R8G8B8A8_UNORM, false);
    ID3D12Resource *c2 = texture(16, 1, DXGI_FORMAT_R8G8B8A8_UNORM, false);
    ID3D12Resource *c3 = texture(8, 1, DXGI_FORMAT_R8G8B8A8_UNORM, false);
    ID3D12Resource *vol = texture(16, 6, DXGI_FORMAT_R8G8B8A8_UNORM, false, true);
    if (!vol || !arr || !t1 || !t2 || !t3 || !ds || !t4 || !c1 || !c2 || !c3) { std::printf("FAIL: texture creation\n"); return 1; }
    D3D12_RENDER_TARGET_VIEW_DESC av = {}; av.Format = DXGI_FORMAT_R8G8B8A8_UNORM; av.ViewDimension = D3D12_RTV_DIMENSION_TEXTURE2DARRAY;
    av.Texture2DArray.ArraySize = 6;
    dev->CreateRenderTargetView(arr, &av, rtv(0));
    av.Texture2DArray.FirstArraySlice = 1; av.Texture2DArray.ArraySize = 4;
    dev->CreateRenderTargetView(arr, &av, rtv(1));
    dev->CreateRenderTargetView(t1, nullptr, rtv(2));
    dev->CreateRenderTargetView(t2, nullptr, rtv(3));
    dev->CreateRenderTargetView(t3, nullptr, rtv(4));
    dev->CreateRenderTargetView(t4, nullptr, rtv(5));
    dev->CreateRenderTargetView(c1, nullptr, rtv(6));
    dev->CreateRenderTargetView(c2, nullptr, rtv(7));
    dev->CreateRenderTargetView(c3, nullptr, rtv(8));
    D3D12_RENDER_TARGET_VIEW_DESC vv = {}; vv.Format = DXGI_FORMAT_R8G8B8A8_UNORM; vv.ViewDimension = D3D12_RTV_DIMENSION_TEXTURE3D;
    vv.Texture3D.WSize = (UINT)-1;
    dev->CreateRenderTargetView(vol, &vv, rtv(9));
    vv.Texture3D.FirstWSlice = 1; vv.Texture3D.WSize = 4;
    dev->CreateRenderTargetView(vol, &vv, rtv(10));
    dev->CreateDepthStencilView(ds, nullptr, dsvs->GetCPUDescriptorHandleForHeapStart());

    ID3D12CommandAllocator *alloc[5];
    ID3D12GraphicsCommandList *l[5];
    for (int i = 0; i < 5; i++) {
        CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc[i]));
        CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc[i], nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&l[i]));
    }
    const float red[4] = { 1, 0, 0, 1 }, green[4] = { 0, 1, 0, 1 }, blue[4] = { 0, 0, 1, 1 }, half[4] = { 0.5f, 0, 0, 0 }, yellow[4] = { 1, 1, 0, 1 };

    // A, first call: all 6 slices red.
    l[0]->ClearRenderTargetView(rtv(0), red, 0, nullptr);
    l[0]->ClearRenderTargetView(rtv(9), red, 0, nullptr);
    CHECK(l[0]->Close());
    queue->ExecuteCommandLists(1, (ID3D12CommandList **)&l[0]);
    // A, second call: slices 1-4 green, then every slice out. B in the same list.
    l[1]->ClearRenderTargetView(rtv(1), green, 0, nullptr);
    to_copy(l[1], arr, false);
    for (UINT s = 0; s < 6; s++)
        copy_out(l[1], arr, s, DXGI_FORMAT_R8G8B8A8_UNORM, 16, s);
    l[1]->ClearRenderTargetView(rtv(10), green, 0, nullptr);
    to_copy(l[1], vol, false);
    for (UINT s = 0; s < 6; s++)
        copy_out(l[1], vol, 0, DXGI_FORMAT_R8G8B8A8_UNORM, 16, 14 + s, (int)s);
    l[1]->ClearRenderTargetView(rtv(2), blue, 0, nullptr);
    l[1]->ClearRenderTargetView(rtv(3), green, 0, nullptr);
    l[1]->ClearRenderTargetView(rtv(4), half, 0, nullptr);
    l[1]->ClearDepthStencilView(dsvs->GetCPUDescriptorHandleForHeapStart(), D3D12_CLEAR_FLAG_DEPTH, 0.75f, 0, 0, nullptr);
    l[1]->ClearRenderTargetView(rtv(5), yellow, 0, nullptr);
    to_copy(l[1], t1, false); to_copy(l[1], t2, false); to_copy(l[1], t3, false); to_copy(l[1], ds, true); to_copy(l[1], t4, false);
    copy_out(l[1], t1, 0, DXGI_FORMAT_R8G8B8A8_UNORM, 16, 6);
    copy_out(l[1], t2, 0, DXGI_FORMAT_R16G16B16A16_FLOAT, 16, 7);
    copy_out(l[1], t3, 0, DXGI_FORMAT_R32_FLOAT, 16, 8);
    copy_out(l[1], ds, 0, DXGI_FORMAT_R32_FLOAT, 16, 9);
    copy_out(l[1], t4, 0, DXGI_FORMAT_R8G8B8A8_UNORM, 8, 10);
    CHECK(l[1]->Close());
    queue->ExecuteCommandLists(1, (ID3D12CommandList **)&l[1]);
    // C: three lists in one call.
    l[2]->ClearRenderTargetView(rtv(6), blue, 0, nullptr);
    l[2]->ClearRenderTargetView(rtv(7), red, 0, nullptr);
    CHECK(l[2]->Close());
    l[3]->ClearRenderTargetView(rtv(7), green, 0, nullptr);
    l[3]->ClearRenderTargetView(rtv(8), yellow, 0, nullptr);
    CHECK(l[3]->Close());
    to_copy(l[4], c1, false); to_copy(l[4], c2, false); to_copy(l[4], c3, false);
    copy_out(l[4], c1, 0, DXGI_FORMAT_R8G8B8A8_UNORM, 16, 11);
    copy_out(l[4], c2, 0, DXGI_FORMAT_R8G8B8A8_UNORM, 16, 12);
    copy_out(l[4], c3, 0, DXGI_FORMAT_R8G8B8A8_UNORM, 8, 13);
    CHECK(l[4]->Close());
    queue->ExecuteCommandLists(3, (ID3D12CommandList **)&l[2]);

    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    queue->Signal(fence, 1);
    fence->SetEventOnCompletion(1, ev);
    if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: timeout\n"); return 1; }

    uint8_t *m; CHECK(rb->Map(0, nullptr, (void **)&m));
    const uint32_t R = 0xff0000ffu, G = 0xff00ff00u, B = 0xffff0000u, Y = 0xff00ffffu;
    const uint16_t hg[4] = { 0, 0x3c00, 0, 0x3c00 };
    const float fh = 0.5f, fd = 0.75f;
    char what[32];
    for (UINT s = 0; s < 6; s++) {
        std::snprintf(what, sizeof(what), "A slice %u", s);
        expect(m, s, 16, 4, s == 0 || s == 5 ? &R : &G, what);
    }
    for (UINT s = 0; s < 6; s++) {
        std::snprintf(what, sizeof(what), "D depth plane %u", s);
        expect(m, 14 + s, 16, 4, s == 0 || s == 5 ? &R : &G, what);
    }
    expect(m, 6, 16, 4, &B, "B rgba8");
    expect(m, 7, 16, 8, hg, "B rgba16f");
    expect(m, 8, 16, 4, &fh, "B r32f");
    expect(m, 9, 16, 4, &fd, "B depth");
    expect(m, 10, 8, 4, &Y, "B 8x8");
    expect(m, 11, 16, 4, &B, "C first list");
    expect(m, 12, 16, 4, &G, "C cleared twice");
    expect(m, 13, 8, 4, &Y, "C second list");
    rb->Unmap(0, nullptr);
    std::printf("clear fold: %u texels wrong\n%s\n", bad, bad ? "FAIL" : "PASS");
    return bad ? 1 : 0;
}
