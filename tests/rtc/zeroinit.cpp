/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * New render targets and depth buffers read as zero before anything is written to them (src/unix/src/texinit.rs):
 * committed ones (D3D12 guarantees it) and ones placed in a new heap (Windows zeroes heap memory, and games rely on it).
 * Also: a target placed over a live one leaves the live one's contents alone, even though it is created between the
 * live one's clear and its readback.
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdint>
#include <cstdio>
#include <cstring>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); return 1; } } while (0)

static ID3D12Device *dev;
static ID3D12CommandQueue *queue;
static ID3D12CommandAllocator *alloc;
static ID3D12GraphicsCommandList *list;
static ID3D12Fence *fence;
static HANDLE ev;
static UINT64 value;

static bool run()
{
    if (FAILED(list->Close())) return false;
    ID3D12CommandList *l[] = { list };
    queue->ExecuteCommandLists(1, l);
    queue->Signal(fence, ++value);
    fence->SetEventOnCompletion(value, ev);
    if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) return false;
    alloc->Reset();
    return SUCCEEDED(list->Reset(alloc, nullptr));
}

static const UINT W = 302, H = 196; /* an odd size, as in the game that showed the bug */

static D3D12_RESOURCE_DESC target(DXGI_FORMAT f, D3D12_RESOURCE_FLAGS flags, UINT layers, UINT mips)
{
    D3D12_RESOURCE_DESC d = {}; d.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; d.Width = W; d.Height = H; d.DepthOrArraySize = (UINT16)layers;
    d.MipLevels = (UINT16)mips; d.Format = f; d.SampleDesc.Count = 1; d.Flags = flags;
    return d;
}

/* Non-zero bytes of every subresource of `t`, read back from `state`. */
static long nonzero(ID3D12Resource *t, D3D12_RESOURCE_STATES state, uint32_t *first)
{
    D3D12_RESOURCE_DESC d = t->GetDesc();
    UINT n = d.DepthOrArraySize * d.MipLevels;
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT fp[16]; UINT rows[16]; UINT64 row[16], total;
    dev->GetCopyableFootprints(&d, 0, n, 0, fp, rows, row, &total);
    D3D12_HEAP_PROPERTIES rp = {}; rp.Type = D3D12_HEAP_TYPE_READBACK;
    D3D12_RESOURCE_DESC bd = {}; bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; bd.Width = total; bd.Height = 1; bd.DepthOrArraySize = 1;
    bd.MipLevels = 1; bd.SampleDesc.Count = 1; bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    ID3D12Resource *rb;
    if (FAILED(dev->CreateCommittedResource(&rp, D3D12_HEAP_FLAG_NONE, &bd, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&rb))) return -1;
    D3D12_RESOURCE_BARRIER b = {}; b.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
    b.Transition = { t, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, state, D3D12_RESOURCE_STATE_COPY_SOURCE };
    list->ResourceBarrier(1, &b);
    for (UINT i = 0; i < n; i++) {
        D3D12_TEXTURE_COPY_LOCATION src = {}, dst = {};
        src.pResource = t; src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX; src.SubresourceIndex = i;
        dst.pResource = rb; dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT; dst.PlacedFootprint = fp[i];
        list->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);
    }
    if (!run()) return -1;
    uint8_t *m; if (FAILED(rb->Map(0, nullptr, (void **)&m))) return -1;
    long bad = 0;
    std::memcpy(first, m, 4);
    for (UINT i = 0; i < n; i++)
        for (UINT y = 0; y < rows[i]; y++)
            for (UINT64 x = 0; x < row[i]; x++)
                bad += m[fp[i].Offset + (UINT64)y * fp[i].Footprint.RowPitch + x] != 0;
    rb->Unmap(0, nullptr);
    rb->Release();
    return bad;
}

int main()
{
    CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));
    CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = D3D12_HEAP_TYPE_DEFAULT;
    const D3D12_RESOURCE_FLAGS RT = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, UAV = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, DS = D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
    struct { const char *name; DXGI_FORMAT f; D3D12_RESOURCE_FLAGS flags; UINT layers, mips; } cases[] = {
        { "RGBA16F", DXGI_FORMAT_R16G16B16A16_FLOAT, RT, 1, 1 },
        { "RGBA16F +UAV", DXGI_FORMAT_R16G16B16A16_FLOAT, RT | UAV, 1, 1 },
        { "RGBA8 2 layers 3 mips", DXGI_FORMAT_R8G8B8A8_UNORM, RT, 2, 3 },
        { "R11G11B10F", DXGI_FORMAT_R11G11B10_FLOAT, RT, 1, 1 },
        { "D32F", DXGI_FORMAT_D32_FLOAT, DS, 1, 1 },
    };
    int bad = 0;
    for (auto &c : cases) {
        D3D12_RESOURCE_DESC d = target(c.f, c.flags, c.layers, c.mips);
        D3D12_RESOURCE_STATES st = c.flags & DS ? D3D12_RESOURCE_STATE_DEPTH_WRITE : D3D12_RESOURCE_STATE_RENDER_TARGET;
        for (int placed = 0; placed < 2; placed++) {
            ID3D12Resource *t; ID3D12Heap *heap = nullptr;
            if (placed) {
                D3D12_HEAP_DESC hd = {}; hd.SizeInBytes = 4 << 20; hd.Properties = hp; hd.Flags = D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES;
                CHECK(dev->CreateHeap(&hd, __uuidof(ID3D12Heap), (void **)&heap));
                CHECK(dev->CreatePlacedResource(heap, 65536, &d, st, nullptr, __uuidof(ID3D12Resource), (void **)&t));
            } else
                CHECK(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, st, nullptr, __uuidof(ID3D12Resource), (void **)&t));
            uint32_t first = 0;
            long n = nonzero(t, st, &first);
            std::printf("  %-22s %-9s %ld non-zero bytes, first texel %08x\n", c.name, placed ? "placed" : "committed", n, first);
            bad += n != 0;
            t->Release();
            if (heap) heap->Release();
        }
    }

    /* A is cleared to 1.0; B is created over it, never used; A must still be 1.0. */
    D3D12_HEAP_DESC hd = {}; hd.SizeInBytes = 4 << 20; hd.Properties = hp; hd.Flags = D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES;
    ID3D12Heap *heap; CHECK(dev->CreateHeap(&hd, __uuidof(ID3D12Heap), (void **)&heap));
    D3D12_RESOURCE_DESC d = target(DXGI_FORMAT_R8G8B8A8_UNORM, RT, 1, 1);
    ID3D12Resource *a, *b;
    CHECK(dev->CreatePlacedResource(heap, 0, &d, D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr, __uuidof(ID3D12Resource), (void **)&a));
    D3D12_DESCRIPTOR_HEAP_DESC rh = {}; rh.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV; rh.NumDescriptors = 1;
    ID3D12DescriptorHeap *rtvs; CHECK(dev->CreateDescriptorHeap(&rh, __uuidof(ID3D12DescriptorHeap), (void **)&rtvs));
    dev->CreateRenderTargetView(a, nullptr, rtvs->GetCPUDescriptorHandleForHeapStart());
    const float one[4] = { 1, 1, 1, 1 };
    list->ClearRenderTargetView(rtvs->GetCPUDescriptorHandleForHeapStart(), one, 0, nullptr);
    if (!run()) { std::printf("FAIL: timeout\n"); return 1; }
    CHECK(dev->CreatePlacedResource(heap, 65536, &d, D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr, __uuidof(ID3D12Resource), (void **)&b));
    uint32_t first = 0;
    long n = nonzero(a, D3D12_RESOURCE_STATE_RENDER_TARGET, &first);
    std::printf("  live target under a new one: %ld of %ld bytes kept\n", n, (long)W * H * 4);
    bad += n != (long)W * H * 4;
    std::printf("%s\n", bad ? "FAIL" : "PASS");
    return bad ? 1 : 0;
}
