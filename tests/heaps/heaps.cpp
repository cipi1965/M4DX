/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * P2 test: heaps, placed resources and texture copies (no window).
 *  1. GetResourceAllocationInfo: 64 KiB granularity, sane sizes.
 *  2. Upload, default and readback ID3D12Heaps with placed buffers and textures.
 *  3. buffer -> texture (CopyTextureRegion, footprint), texture -> texture with a box,
 *     CopyResource texture -> texture, texture -> buffer into a placed readback buffer;
 *     every texel checked on the CPU.
 *  4. 1D / 3D / cube / cube-array / 2D-array textures and their SRVs (non-null descriptors).
 *  5. A write-watch buffer released while a queue still has work: its memory stays mapped until that work is done.
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdint>
#include <initializer_list>
#include <cstdio>
#include <cstring>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); return 1; } } while (0)

static int failures;
#define EXPECT(c) do { if (!(c)) { std::printf("  FAIL line %d: %s\n", __LINE__, #c); failures++; } } while (0)

static D3D12_RESOURCE_DESC tex_desc(D3D12_RESOURCE_DIMENSION dim, UINT w, UINT h, UINT16 depth, UINT16 mips, DXGI_FORMAT f)
{
    D3D12_RESOURCE_DESC d = {};
    d.Dimension = dim; d.Width = w; d.Height = h; d.DepthOrArraySize = depth; d.MipLevels = mips; d.Format = f; d.SampleDesc.Count = 1;
    return d;
}
static D3D12_RESOURCE_DESC buf_desc(UINT64 size)
{
    D3D12_RESOURCE_DESC d = {};
    d.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; d.Width = size; d.Height = 1; d.DepthOrArraySize = 1; d.MipLevels = 1;
    d.SampleDesc.Count = 1; d.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    return d;
}

int main()
{
    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    std::printf("allocation info\n");
    D3D12_RESOURCE_DESC big = tex_desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 256, 256, 1, 0, DXGI_FORMAT_R8G8B8A8_UNORM);
    D3D12_RESOURCE_ALLOCATION_INFO ai = dev->GetResourceAllocationInfo(0, 1, &big);
    std::printf("  256x256 RGBA8 full chain: size %llu align %llu\n", (unsigned long long)ai.SizeInBytes, (unsigned long long)ai.Alignment);
    EXPECT(ai.Alignment == 65536 && ai.SizeInBytes >= 256 * 256 * 4 && ai.SizeInBytes % 65536 == 0 && ai.SizeInBytes < 4 * 256 * 256 * 4);
    D3D12_RESOURCE_DESC bd = buf_desc(1000);
    ai = dev->GetResourceAllocationInfo(0, 1, &bd);
    EXPECT(ai.SizeInBytes == 65536 && ai.Alignment == 65536);

    std::printf("placed resources\n");
    auto make_heap = [&](D3D12_HEAP_TYPE t, UINT64 size) {
        D3D12_HEAP_DESC hd = {}; hd.SizeInBytes = size; hd.Properties.Type = t; hd.Alignment = 65536;
        ID3D12Heap *h = nullptr;
        dev->CreateHeap(&hd, __uuidof(ID3D12Heap), (void **)&h);
        return h;
    };
    ID3D12Heap *up_heap = make_heap(D3D12_HEAP_TYPE_UPLOAD, 1 << 20), *def_heap = make_heap(D3D12_HEAP_TYPE_DEFAULT, 4 << 20),
               *rb_heap = make_heap(D3D12_HEAP_TYPE_READBACK, 1 << 20);
    EXPECT(up_heap && def_heap && rb_heap);
    if (!up_heap || !def_heap || !rb_heap) { std::printf("FAIL\n"); return 1; }

    const UINT W = 64, H = 64;
    D3D12_RESOURCE_DESC td = tex_desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, W, H, 1, 1, DXGI_FORMAT_R8G8B8A8_UNORM);
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT fp; UINT64 total;
    dev->GetCopyableFootprints(&td, 0, 1, 0, &fp, nullptr, nullptr, &total);
    bd = buf_desc(total);
    ID3D12Resource *up, *ta, *tb, *tc, *rb;
    CHECK(dev->CreatePlacedResource(up_heap, 65536, &bd, D3D12_RESOURCE_STATE_GENERIC_READ, nullptr, __uuidof(ID3D12Resource), (void **)&up));
    CHECK(dev->CreatePlacedResource(def_heap, 0, &td, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&ta));
    CHECK(dev->CreatePlacedResource(def_heap, 1 << 20, &td, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&tb));
    D3D12_HEAP_PROPERTIES dp = {}; dp.Type = D3D12_HEAP_TYPE_DEFAULT;
    CHECK(dev->CreateCommittedResource(&dp, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&tc));
    CHECK(dev->CreatePlacedResource(rb_heap, 0, &bd, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&rb));
    EXPECT(up->GetGPUVirtualAddress() != 0);
    /* Placement beyond the heap must fail. */
    ID3D12Resource *bad = nullptr;
    EXPECT(FAILED(dev->CreatePlacedResource(up_heap, 1 << 20, &bd, D3D12_RESOURCE_STATE_GENERIC_READ, nullptr, __uuidof(ID3D12Resource), (void **)&bad)));

    uint8_t *m; CHECK(up->Map(0, nullptr, (void **)&m));
    for (UINT y = 0; y < H; y++)
        for (UINT x = 0; x < W; x++) {
            uint8_t *p = m + fp.Offset + y * fp.Footprint.RowPitch + x * 4;
            p[0] = (uint8_t)(x * 4); p[1] = (uint8_t)(y * 4); p[2] = (uint8_t)(x ^ y); p[3] = 255;
        }
    up->Unmap(0, nullptr);

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    D3D12_TEXTURE_COPY_LOCATION buf_loc = {}, a_loc = {}, b_loc = {}, c_loc = {}, rb_loc = {};
    buf_loc.pResource = up; buf_loc.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT; buf_loc.PlacedFootprint = fp;
    a_loc.pResource = ta; a_loc.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
    b_loc = a_loc; b_loc.pResource = tb;
    c_loc = a_loc; c_loc.pResource = tc;
    rb_loc = buf_loc; rb_loc.pResource = rb;
    /* upload -> A; A -> B: whole, then the 16x16 block at (8,8) of A goes to (40,40) of B; B -> C (CopyResource); C -> readback */
    list->CopyTextureRegion(&a_loc, 0, 0, 0, &buf_loc, nullptr);
    list->CopyTextureRegion(&b_loc, 0, 0, 0, &a_loc, nullptr);
    D3D12_BOX box = { 8, 8, 0, 24, 24, 1 };
    list->CopyTextureRegion(&b_loc, 40, 40, 0, &a_loc, &box);
    list->CopyResource(tc, tb);
    list->CopyTextureRegion(&rb_loc, 0, 0, 0, &c_loc, nullptr);
    CHECK(list->Close());
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    CHECK(queue->Signal(fence, 1));
    CHECK(fence->SetEventOnCompletion(1, ev));
    if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: fence timeout\n"); return 1; }
    UINT64 fv = 1;

    std::printf("copies\n");
    CHECK(rb->Map(0, nullptr, (void **)&m));
    UINT wrong = 0;
    for (UINT y = 0; y < H; y++)
        for (UINT x = 0; x < W; x++) {
            UINT sx = x, sy = y;
            if (x >= 40 && x < 56 && y >= 40 && y < 56) { sx = x - 32; sy = y - 32; }
            const uint8_t *p = m + fp.Offset + y * fp.Footprint.RowPitch + x * 4;
            if (p[0] != (uint8_t)(sx * 4) || p[1] != (uint8_t)(sy * 4) || p[2] != (uint8_t)(sx ^ sy) || p[3] != 255) {
                if (wrong < 4) std::printf("  texel (%u,%u) = %u %u %u %u\n", x, y, p[0], p[1], p[2], p[3]);
                wrong++;
            }
        }
    rb->Unmap(0, nullptr);
    std::printf("  %u of %u texels wrong\n", wrong, W * H);
    EXPECT(wrong == 0);

    std::printf("BC1 / BC3 round trip (mips 0 and 1)\n");
    for (DXGI_FORMAT bf : { DXGI_FORMAT_BC1_UNORM, DXGI_FORMAT_BC3_UNORM }) {
        D3D12_RESOURCE_DESC bcd = tex_desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 64, 32, 1, 2, bf);
        D3D12_PLACED_SUBRESOURCE_FOOTPRINT fps[2]; UINT rows2[2]; UINT64 rs2[2], tot2;
        dev->GetCopyableFootprints(&bcd, 0, 2, 0, fps, rows2, rs2, &tot2);
        ID3D12Resource *bct, *bup, *brb;
        CHECK(dev->CreateCommittedResource(&dp, D3D12_HEAP_FLAG_NONE, &bcd, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&bct));
        D3D12_HEAP_PROPERTIES uhp = {}; uhp.Type = D3D12_HEAP_TYPE_UPLOAD;
        D3D12_RESOURCE_DESC ubd = buf_desc(tot2);
        CHECK(dev->CreateCommittedResource(&uhp, D3D12_HEAP_FLAG_NONE, &ubd, D3D12_RESOURCE_STATE_GENERIC_READ, nullptr, __uuidof(ID3D12Resource), (void **)&bup));
        uhp.Type = D3D12_HEAP_TYPE_READBACK;
        CHECK(dev->CreateCommittedResource(&uhp, D3D12_HEAP_FLAG_NONE, &ubd, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&brb));
        uint8_t *bm; CHECK(bup->Map(0, nullptr, (void **)&bm));
        for (UINT64 i = 0; i < tot2; i++) bm[i] = (uint8_t)(i * 7 + 3);
        bup->Unmap(0, nullptr);
        alloc->Reset();
        list->Reset(alloc, nullptr);
        for (UINT sub = 0; sub < 2; sub++) {
            D3D12_TEXTURE_COPY_LOCATION t = {}, b = {};
            t.pResource = bct; t.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX; t.SubresourceIndex = sub;
            b.pResource = bup; b.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT; b.PlacedFootprint = fps[sub];
            list->CopyTextureRegion(&t, 0, 0, 0, &b, nullptr);
            b.pResource = brb;
            list->CopyTextureRegion(&b, 0, 0, 0, &t, nullptr);
        }
        CHECK(list->Close());
        queue->ExecuteCommandLists(1, lists);
        CHECK(queue->Signal(fence, ++fv));
        CHECK(fence->SetEventOnCompletion(fv, ev));
        if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: fence timeout\n"); return 1; }
        uint8_t *src; CHECK(bup->Map(0, nullptr, (void **)&src));
        CHECK(brb->Map(0, nullptr, (void **)&bm));
        UINT bad = 0;
        for (UINT sub = 0; sub < 2; sub++)
            for (UINT r = 0; r < rows2[sub]; r++)
                bad += std::memcmp(src + fps[sub].Offset + r * fps[sub].Footprint.RowPitch, bm + fps[sub].Offset + r * fps[sub].Footprint.RowPitch, (size_t)rs2[sub]) != 0;
        std::printf("  format %d: %u bad block rows (mip0 %ux%u pitch %u rows %u)\n", (int)bf, bad, fps[0].Footprint.Width, fps[0].Footprint.Height,
                    fps[0].Footprint.RowPitch, rows2[0]);
        EXPECT(bad == 0);
        bup->Unmap(0, nullptr);
        brb->Unmap(0, nullptr);
    }

    std::printf("texture dimensions and views\n");
    D3D12_DESCRIPTOR_HEAP_DESC hd = {}; hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV; hd.NumDescriptors = 8;
    ID3D12DescriptorHeap *heap; CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&heap));
    UINT inc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    struct Case { const char *name; D3D12_RESOURCE_DESC desc; D3D12_SRV_DIMENSION view; } cases[] = {
        { "1D", tex_desc(D3D12_RESOURCE_DIMENSION_TEXTURE1D, 64, 1, 1, 0, DXGI_FORMAT_R8G8B8A8_UNORM), D3D12_SRV_DIMENSION_TEXTURE1D },
        { "3D", tex_desc(D3D12_RESOURCE_DIMENSION_TEXTURE3D, 16, 16, 16, 0, DXGI_FORMAT_R16G16B16A16_FLOAT), D3D12_SRV_DIMENSION_TEXTURE3D },
        { "cube", tex_desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 32, 32, 6, 0, DXGI_FORMAT_R8G8B8A8_UNORM), D3D12_SRV_DIMENSION_TEXTURECUBE },
        { "cube array", tex_desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 32, 32, 12, 1, DXGI_FORMAT_R8G8B8A8_UNORM), D3D12_SRV_DIMENSION_TEXTURECUBEARRAY },
        { "2D array slice 2..3", tex_desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 32, 32, 4, 1, DXGI_FORMAT_R8G8B8A8_TYPELESS), D3D12_SRV_DIMENSION_TEXTURE2DARRAY },
        { "BC1 2D", tex_desc(D3D12_RESOURCE_DIMENSION_TEXTURE2D, 64, 64, 1, 0, DXGI_FORMAT_BC1_UNORM), D3D12_SRV_DIMENSION_TEXTURE2D },
    };
    for (UINT i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
        ID3D12Resource *t = nullptr;
        HRESULT hr = dev->CreateCommittedResource(&dp, D3D12_HEAP_FLAG_NONE, &cases[i].desc, D3D12_RESOURCE_STATE_COMMON, nullptr, __uuidof(ID3D12Resource), (void **)&t);
        D3D12_SHADER_RESOURCE_VIEW_DESC sv = {};
        sv.Format = cases[i].desc.Format == DXGI_FORMAT_R8G8B8A8_TYPELESS ? DXGI_FORMAT_R8G8B8A8_UNORM_SRGB : cases[i].desc.Format;
        sv.ViewDimension = cases[i].view;
        sv.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
        switch (cases[i].view) {
        case D3D12_SRV_DIMENSION_TEXTURE1D: sv.Texture1D.MipLevels = UINT(-1); break;
        case D3D12_SRV_DIMENSION_TEXTURE3D: sv.Texture3D.MipLevels = UINT(-1); break;
        case D3D12_SRV_DIMENSION_TEXTURECUBE: sv.TextureCube.MipLevels = UINT(-1); break;
        case D3D12_SRV_DIMENSION_TEXTURECUBEARRAY: sv.TextureCubeArray.MipLevels = 1; sv.TextureCubeArray.NumCubes = 2; break;
        case D3D12_SRV_DIMENSION_TEXTURE2DARRAY: sv.Texture2DArray.MipLevels = 1; sv.Texture2DArray.FirstArraySlice = 2; sv.Texture2DArray.ArraySize = 2; break;
        default: sv.Texture2D.MipLevels = UINT(-1); break;
        }
        D3D12_CPU_DESCRIPTOR_HANDLE h = heap->GetCPUDescriptorHandleForHeapStart(); h.ptr += i * inc;
        uint64_t view_id = 0;
        if (SUCCEEDED(hr)) {
            dev->CreateShaderResourceView(t, &sv, h);
            std::memcpy(&view_id, reinterpret_cast<const uint8_t *>(h.ptr) + 8, 8); /* IRDescriptorTableEntry.textureViewID */
        }
        D3D12_RESOURCE_DESC got = {};
        if (t) t->GetDesc(&got);
        std::printf("  %-20s create 0x%08lx, mips %u, view id %s\n", cases[i].name, (unsigned long)hr, got.MipLevels, view_id ? "set" : "NULL");
        EXPECT(SUCCEEDED(hr) && view_id != 0);
    }

    /* A released write-watch buffer: Metal's buffer over its pages waits for the queue, so the pages have to. */
    {
        auto watched = [&](void **mapped) {
            D3D12_HEAP_PROPERTIES hp = {};
            hp.Type = D3D12_HEAP_TYPE_UPLOAD;
            D3D12_RESOURCE_DESC d = buf_desc(65536);
            ID3D12Resource *b = nullptr;
            if (SUCCEEDED(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_ALLOW_WRITE_WATCH, &d, D3D12_RESOURCE_STATE_GENERIC_READ, nullptr, __uuidof(ID3D12Resource), (void **)&b)))
                b->Map(0, nullptr, mapped);
            return b;
        };
        auto state = [](void *p) {
            MEMORY_BASIC_INFORMATION i = {};
            VirtualQuery(p, &i, sizeof(i));
            return i.State;
        };
        ID3D12CommandQueue *q; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&q));
        ID3D12Fence *gate; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&gate));
        ID3D12CommandAllocator *a; CHECK(dev->CreateCommandAllocator(qd.Type, __uuidof(ID3D12CommandAllocator), (void **)&a));
        ID3D12GraphicsCommandList *l; CHECK(dev->CreateCommandList(0, qd.Type, a, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&l));
        CHECK(l->Close());
        void *p = nullptr, *p2 = nullptr;
        ID3D12Resource *b = watched(&p);
        EXPECT(b && p);
        /* The list behind the gate doesn't use the buffer, and nothing reads the memory on the GPU. */
        q->Wait(gate, 1);
        ID3D12CommandList *ls[] = { l };
        q->ExecuteCommandLists(1, ls);
        q->Signal(gate, 2);
        b->Release();
        if (state(p) != MEM_COMMIT) {
            std::printf("FAIL: a write-watch buffer's memory went while the GPU had work left\n");
            std::fflush(stdout);
            ExitProcess(1); /* the gate stays shut: no GPU work runs with the memory gone */
        }
        gate->Signal(1);
        CHECK(gate->SetEventOnCompletion(2, nullptr));
        /* Freed when the next such buffer comes, once the GPU is done (its report may take a moment). */
        bool freed = false;
        for (int i = 0; i < 100 && !freed; i++) {
            Sleep(10);
            ID3D12Resource *b2 = watched(&p2);
            freed = p2 == p || state(p) != MEM_COMMIT;
            b2->Release();
        }
        EXPECT(freed);
        l->Release(); a->Release(); gate->Release(); q->Release();
    }

    std::printf("%s (%d failures)\n", failures ? "FAIL" : "PASS", failures);
    return failures ? 1 : 0;
}
