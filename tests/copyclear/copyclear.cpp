/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Copies and clears that cover only a part, each checked together with what must stay untouched:
 *   A  CopyTextureRegion without a box from a 64x64 texture into the middle of a 128x128 footprint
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

int main()
{
    CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));
    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList4 *list;
    CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList4), (void **)&list));

    D3D12_DESCRIPTOR_HEAP_DESC hd = {}; hd.NumDescriptors = 4; hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV;
    ID3D12DescriptorHeap *rtvs;
    CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&rtvs));

    /* A */
    D3D12_HEAP_DESC heap_desc = {}; heap_desc.SizeInBytes = 32 << 20; heap_desc.Properties.Type = D3D12_HEAP_TYPE_DEFAULT;
    heap_desc.Flags = D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES;
    ID3D12Heap *heap; CHECK(dev->CreateHeap(&heap_desc, __uuidof(ID3D12Heap), (void **)&heap));
    D3D12_RESOURCE_DESC td = tex_desc(DXGI_FORMAT_R8G8B8A8_UNORM, 64, 1, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET);
    ID3D12Resource *tex;
    CHECK(dev->CreatePlacedResource(heap, 16 << 20, &td, D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr, __uuidof(ID3D12Resource), (void **)&tex));
    const UINT pitch = 128 * 4, words = 1 << 18; /* 1 MiB, the footprint is 64 KiB */
    ID3D12Resource *atlas = buffer(words * 4, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    if (!atlas) { std::printf("FAIL: buffers\n"); return 1; }
    uint32_t *am;
    CHECK(atlas->Map(0, nullptr, (void **)&am));
    std::memset(am, 0xcd, words * 4);
    dev->CreateRenderTargetView(tex, nullptr, rtvs->GetCPUDescriptorHandleForHeapStart());
    const float red[4] = { 1, 0, 0, 1 };
    list->ClearRenderTargetView(rtvs->GetCPUDescriptorHandleForHeapStart(), red, 0, nullptr);
    transition(list, tex, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
    D3D12_TEXTURE_COPY_LOCATION src = {}, dst = {};
    src.pResource = tex; src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
    dst.pResource = atlas; dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
    dst.PlacedFootprint.Footprint = { DXGI_FORMAT_R8G8B8A8_UNORM, 128, 128, 1, pitch };
    list->CopyTextureRegion(&dst, 32, 32, 0, &src, nullptr);

    CHECK(list->Close());
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    queue->Signal(fence, 1);
    fence->SetEventOnCompletion(1, ev);
    if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: timeout\n"); return 1; }

    UINT bad[1] = {};
    for (UINT i = 0; i < words; i++) {
        UINT x = i % 128, y = i / 128;
        UINT want = x >= 32 && x < 96 && y >= 32 && y < 96 ? 0xff0000ffu : kFill;
        if (am[i] != want && bad[0]++ < 3) std::printf("  A texel %u,%u = %08x, expected %08x\n", x, y, am[i], want);
    }
    std::printf("wrong: A atlas %u\n", bad[0]);
    bool fail = bad[0];
    std::printf("%s\n", fail ? "FAIL" : "PASS");
    return fail;
}
