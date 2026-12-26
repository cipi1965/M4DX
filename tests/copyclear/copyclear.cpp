/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Copies and clears that cover only a part, each checked together with what must stay untouched:
 *   A  CopyTextureRegion without a box from a 64x64 texture into the middle of a 128x128 footprint
 *   B  ClearUnorderedAccessViewUint with a rect on a typed and on a raw buffer view
 *   C  the same on a texture, with a rect that starts left of and above it
 *   D  a render pass whose StencilEndingAccess resolves the stencil plane
 *   E  a render pass that resolves a colour target with an all-zero SrcRect (the whole subresource)
 * The texture of A lies in the middle of a large heap and its buffer has room behind the footprint, so a copy that is
 * too large stays inside mapped memory.
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdint>
#include <cstdio>
#include <cstring>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); return 1; } } while (0)

static ID3D12Device *dev;
static const UINT kFill = 0xcdcdcdcdu;

static D3D12_RESOURCE_DESC tex_desc(DXGI_FORMAT f, UINT size, UINT samples, D3D12_RESOURCE_FLAGS flags)
{
    D3D12_RESOURCE_DESC d = {}; d.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; d.Width = size; d.Height = size; d.DepthOrArraySize = 1;
    d.MipLevels = 1; d.Format = f; d.SampleDesc.Count = samples; d.Flags = flags;
    return d;
}
static ID3D12Resource *committed(const D3D12_RESOURCE_DESC &d, D3D12_HEAP_TYPE t, D3D12_RESOURCE_STATES state)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = t;
    ID3D12Resource *r = nullptr;
    dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, state, nullptr, __uuidof(ID3D12Resource), (void **)&r);
    return r;
}
static ID3D12Resource *buffer(UINT64 size, D3D12_HEAP_TYPE t, D3D12_RESOURCE_FLAGS flags, D3D12_RESOURCE_STATES state)
{
    D3D12_RESOURCE_DESC d = {}; d.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; d.Width = size; d.Height = 1; d.DepthOrArraySize = 1;
    d.MipLevels = 1; d.SampleDesc.Count = 1; d.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR; d.Flags = flags;
    return committed(d, t, state);
}
static void transition(ID3D12GraphicsCommandList *l, ID3D12Resource *r, D3D12_RESOURCE_STATES a, D3D12_RESOURCE_STATES b)
{
    D3D12_RESOURCE_BARRIER br = {};
    br.Transition = { r, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, a, b };
    l->ResourceBarrier(1, &br);
}
static void uav_barrier(ID3D12GraphicsCommandList *l, ID3D12Resource *r)
{
    D3D12_RESOURCE_BARRIER br = {}; br.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV; br.UAV.pResource = r;
    l->ResourceBarrier(1, &br);
}

int main()
{
    CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));
    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList4 *list;
    CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList4), (void **)&list));

    D3D12_DESCRIPTOR_HEAP_DESC hd = {}; hd.NumDescriptors = 4; hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV;
    ID3D12DescriptorHeap *rtvs, *dsvs, *uavs, *visible;
    CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&rtvs));
    hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_DSV;
    CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&dsvs));
    hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
    CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&uavs));
    hd.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&visible));
    const UINT du = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV), dd = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_DSV);
    list->SetDescriptorHeaps(1, &visible);

    /* A */
    D3D12_HEAP_DESC heap_desc = {}; heap_desc.SizeInBytes = 32 << 20; heap_desc.Properties.Type = D3D12_HEAP_TYPE_DEFAULT;
    heap_desc.Flags = D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES;
    ID3D12Heap *heap; CHECK(dev->CreateHeap(&heap_desc, __uuidof(ID3D12Heap), (void **)&heap));
    D3D12_RESOURCE_DESC td = tex_desc(DXGI_FORMAT_R8G8B8A8_UNORM, 64, 1, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET);
    ID3D12Resource *tex;
    CHECK(dev->CreatePlacedResource(heap, 16 << 20, &td, D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr, __uuidof(ID3D12Resource), (void **)&tex));
    const UINT pitch = 128 * 4, words = 1 << 18; /* 1 MiB, the footprint is 64 KiB */
    ID3D12Resource *atlas = buffer(words * 4, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    ID3D12Resource *rb = buffer(1 << 16, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    if (!atlas || !rb) { std::printf("FAIL: buffers\n"); return 1; }
    uint32_t *am, *m;
    CHECK(atlas->Map(0, nullptr, (void **)&am)); CHECK(rb->Map(0, nullptr, (void **)&m));
    std::memset(am, 0xcd, words * 4); std::memset(m, 0xcd, 1 << 16);
    dev->CreateRenderTargetView(tex, nullptr, rtvs->GetCPUDescriptorHandleForHeapStart());
    const float red[4] = { 1, 0, 0, 1 };
    list->ClearRenderTargetView(rtvs->GetCPUDescriptorHandleForHeapStart(), red, 0, nullptr);
    transition(list, tex, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
    D3D12_TEXTURE_COPY_LOCATION src = {}, dst = {};
    src.pResource = tex; src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
    dst.pResource = atlas; dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
    dst.PlacedFootprint.Footprint = { DXGI_FORMAT_R8G8B8A8_UNORM, 128, 128, 1, pitch };
    list->CopyTextureRegion(&dst, 32, 32, 0, &src, nullptr);

    /* B: elements 2..4 of 64, on a typed view and on a raw one */
    ID3D12Resource *buf = buffer(512, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *ut = committed(tex_desc(DXGI_FORMAT_R32_UINT, 16, 1, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS), D3D12_HEAP_TYPE_DEFAULT,
                                   D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    if (!buf || !ut) { std::printf("FAIL: UAV resources\n"); return 1; }
    D3D12_UNORDERED_ACCESS_VIEW_DESC ud[3] = {};
    ud[0].Format = DXGI_FORMAT_R32_UINT; ud[0].ViewDimension = D3D12_UAV_DIMENSION_BUFFER; ud[0].Buffer.NumElements = 64;
    ud[1].Format = DXGI_FORMAT_R32_TYPELESS; ud[1].ViewDimension = D3D12_UAV_DIMENSION_BUFFER; ud[1].Buffer.FirstElement = 64; ud[1].Buffer.NumElements = 64;
    ud[1].Buffer.Flags = D3D12_BUFFER_UAV_FLAG_RAW;
    ud[2].Format = DXGI_FORMAT_R32_UINT; ud[2].ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2D;
    const UINT one[4] = { 1, 1, 1, 1 }, two[4] = { 2, 2, 2, 2 };
    const D3D12_RECT part = { 2, 0, 5, 1 }, outside = { -5, -3, 5, 4 };
    for (UINT i = 0; i < 3; i++) {
        D3D12_CPU_DESCRIPTOR_HANDLE c = uavs->GetCPUDescriptorHandleForHeapStart(), v = visible->GetCPUDescriptorHandleForHeapStart();
        D3D12_GPU_DESCRIPTOR_HANDLE g = visible->GetGPUDescriptorHandleForHeapStart();
        c.ptr += i * du; v.ptr += i * du; g.ptr += i * du;
        ID3D12Resource *r = i == 2 ? ut : buf;
        dev->CreateUnorderedAccessView(r, nullptr, &ud[i], c);
        dev->CreateUnorderedAccessView(r, nullptr, &ud[i], v);
        list->ClearUnorderedAccessViewUint(g, c, r, one, 0, nullptr);
        uav_barrier(list, r);
        list->ClearUnorderedAccessViewUint(g, c, r, two, 1, i == 2 ? &outside : &part);
        uav_barrier(list, r);
    }
    transition(list, buf, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
    transition(list, ut, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
    list->CopyBufferRegion(rb, 0, buf, 0, 512);
    src.pResource = ut; dst.pResource = rb; dst.PlacedFootprint.Offset = 4096;
    dst.PlacedFootprint.Footprint = { DXGI_FORMAT_R32_UINT, 16, 16, 1, 256 };
    list->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);

    /* D */
    ID3D12Resource *ms = committed(tex_desc(DXGI_FORMAT_D32_FLOAT_S8X24_UINT, 64, 4, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_DEPTH_WRITE);
    ID3D12Resource *ss = committed(tex_desc(DXGI_FORMAT_D32_FLOAT_S8X24_UINT, 64, 1, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_DEPTH_WRITE);
    if (!ms || !ss) { std::printf("FAIL: depth textures\n"); return 1; }
    D3D12_CPU_DESCRIPTOR_HANDLE dm = dsvs->GetCPUDescriptorHandleForHeapStart(), dss = dm;
    dss.ptr += dd;
    dev->CreateDepthStencilView(ms, nullptr, dm);
    dev->CreateDepthStencilView(ss, nullptr, dss);
    const D3D12_CLEAR_FLAGS both = D3D12_CLEAR_FLAG_DEPTH | D3D12_CLEAR_FLAG_STENCIL;
    list->ClearDepthStencilView(dss, both, 1.0f, 0x11, 0, nullptr);
    list->ClearDepthStencilView(dm, both, 0.5f, 0x5a, 0, nullptr);
    transition(list, ss, D3D12_RESOURCE_STATE_DEPTH_WRITE, D3D12_RESOURCE_STATE_RESOLVE_DEST);
    D3D12_RENDER_PASS_ENDING_ACCESS_RESOLVE_SUBRESOURCE_PARAMETERS sp = {};
    sp.SrcSubresource = 1; sp.DstSubresource = 1; sp.SrcRect = { 0, 0, 64, 64 };
    D3D12_RENDER_PASS_DEPTH_STENCIL_DESC pd = {};
    pd.cpuDescriptor = dm;
    pd.DepthBeginningAccess.Type = pd.StencilBeginningAccess.Type = D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_PRESERVE;
    pd.DepthEndingAccess.Type = D3D12_RENDER_PASS_ENDING_ACCESS_TYPE_PRESERVE;
    pd.StencilEndingAccess.Type = D3D12_RENDER_PASS_ENDING_ACCESS_TYPE_RESOLVE;
    pd.StencilEndingAccess.Resolve.pSrcResource = ms; pd.StencilEndingAccess.Resolve.pDstResource = ss;
    pd.StencilEndingAccess.Resolve.SubresourceCount = 1; pd.StencilEndingAccess.Resolve.pSubresourceParameters = &sp;
    pd.StencilEndingAccess.Resolve.Format = DXGI_FORMAT_X32_TYPELESS_G8X24_UINT; pd.StencilEndingAccess.Resolve.ResolveMode = D3D12_RESOLVE_MODE_MAX;
    pd.StencilEndingAccess.Resolve.PreserveResolveSource = TRUE;
    list->BeginRenderPass(0, nullptr, &pd, D3D12_RENDER_PASS_FLAG_NONE);
    list->EndRenderPass();
    transition(list, ss, D3D12_RESOURCE_STATE_RESOLVE_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
    src.pResource = ss; src.SubresourceIndex = 1; dst.PlacedFootprint.Offset = 8192;
    dst.PlacedFootprint.Footprint = { DXGI_FORMAT_R8_TYPELESS, 64, 64, 1, 512 };
    list->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);

    /* E */
    ID3D12Resource *mc = committed(tex_desc(DXGI_FORMAT_R8G8B8A8_UNORM, 64, 4, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_RENDER_TARGET);
    ID3D12Resource *sc = committed(tex_desc(DXGI_FORMAT_R8G8B8A8_UNORM, 64, 1, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_RENDER_TARGET);
    if (!mc || !sc) { std::printf("FAIL: colour textures\n"); return 1; }
    const UINT dr = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    D3D12_CPU_DESCRIPTOR_HANDLE cm = rtvs->GetCPUDescriptorHandleForHeapStart(), cs = cm;
    cm.ptr += dr; cs.ptr += 2 * dr;
    dev->CreateRenderTargetView(mc, nullptr, cm);
    dev->CreateRenderTargetView(sc, nullptr, cs);
    const float green[4] = { 0, 1, 0, 1 };
    list->ClearRenderTargetView(cs, red, 0, nullptr);
    list->ClearRenderTargetView(cm, green, 0, nullptr);
    transition(list, sc, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_RESOLVE_DEST);
    D3D12_RENDER_PASS_ENDING_ACCESS_RESOLVE_SUBRESOURCE_PARAMETERS cp = {}; /* SrcRect stays 0, 0, 0, 0 */
    D3D12_RENDER_PASS_RENDER_TARGET_DESC pc = {};
    pc.cpuDescriptor = cm;
    pc.BeginningAccess.Type = D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_PRESERVE;
    pc.EndingAccess.Type = D3D12_RENDER_PASS_ENDING_ACCESS_TYPE_RESOLVE;
    pc.EndingAccess.Resolve.pSrcResource = mc; pc.EndingAccess.Resolve.pDstResource = sc;
    pc.EndingAccess.Resolve.SubresourceCount = 1; pc.EndingAccess.Resolve.pSubresourceParameters = &cp;
    pc.EndingAccess.Resolve.Format = DXGI_FORMAT_R8G8B8A8_UNORM; pc.EndingAccess.Resolve.ResolveMode = D3D12_RESOLVE_MODE_AVERAGE;
    pc.EndingAccess.Resolve.PreserveResolveSource = TRUE;
    list->BeginRenderPass(1, &pc, nullptr, D3D12_RENDER_PASS_FLAG_NONE);
    list->EndRenderPass();
    transition(list, sc, D3D12_RESOURCE_STATE_RESOLVE_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
    src.pResource = sc; src.SubresourceIndex = 0; dst.PlacedFootprint.Offset = 40960; /* behind D's 64 rows of 512 */
    dst.PlacedFootprint.Footprint = { DXGI_FORMAT_R8G8B8A8_UNORM, 64, 64, 1, 256 };
    list->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);

    CHECK(list->Close());
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    queue->Signal(fence, 1);
    fence->SetEventOnCompletion(1, ev);
    if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: timeout\n"); return 1; }

    UINT bad[6] = {};
    for (UINT i = 0; i < words; i++) {
        UINT x = i % 128, y = i / 128;
        UINT want = x >= 32 && x < 96 && y >= 32 && y < 96 ? 0xff0000ffu : kFill;
        if (am[i] != want && bad[0]++ < 3) std::printf("  A texel %u,%u = %08x, expected %08x\n", x, y, am[i], want);
    }
    for (UINT i = 0; i < 128; i++) {
        UINT want = i % 64 >= 2 && i % 64 < 5 ? 2 : 1;
        if (m[i] != want && bad[1 + i / 64]++ < 3) std::printf("  B %s element %u = %u, expected %u\n", i < 64 ? "typed" : "raw", i % 64, m[i], want);
    }
    for (UINT i = 0; i < 256; i++) {
        UINT x = i % 16, y = i / 16, got = m[1024 + y * 64 + x], want = x < 5 && y < 4 ? 2 : 1;
        if (got != want && bad[3]++ < 3) std::printf("  C texel %u,%u = %u, expected %u\n", x, y, got, want);
    }
    for (UINT i = 0; i < 4096; i++) {
        uint8_t got = reinterpret_cast<uint8_t *>(m)[8192 + i / 64 * 512 + i % 64];
        if (got != 0x5a && bad[4]++ < 3) std::printf("  D stencil %u,%u = %02x, expected 5a\n", i % 64, i / 64, got);
    }
    for (UINT i = 0; i < 4096; i++) {
        UINT got = m[10240 + i];
        if (got != 0xff00ff00u && bad[5]++ < 3) std::printf("  E colour %u,%u = %08x, expected ff00ff00\n", i % 64, i / 64, got);
    }
    std::printf("wrong: A atlas %u, B typed %u raw %u, C texture %u, D stencil %u, E colour %u\n", bad[0], bad[1], bad[2], bad[3], bad[4], bad[5]);
    bool fail = bad[0] || bad[1] || bad[2] || bad[3] || bad[4] || bad[5];
    std::printf("%s\n", fail ? "FAIL" : "PASS");
    return fail;
}
