/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * Block-compressed texture reads: an 8x8 BC1 texture (four blocks, all four palette indices)
 * uploaded with CopyTextureRegion and read back by a compute shader with Texture2D.Load
 * (bc_cs.dxil). The decoded texels must match a CPU BC1 decode.
 * Usage: bctest.exe <dir with bc_cs.dxil>
 */
#include <windows.h>
#include <d3d12.h>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <string>
#include <vector>

#define CHECK(x) do { HRESULT hr_ = (x); if (FAILED(hr_)) { std::printf("FAIL: %s = 0x%08lx\n", #x, (unsigned long)hr_); return 1; } } while (0)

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

static ID3D12Resource *buffer(ID3D12Device *dev, D3D12_HEAP_TYPE t, UINT64 size, D3D12_RESOURCE_FLAGS flags = D3D12_RESOURCE_FLAG_NONE)
{
    D3D12_HEAP_PROPERTIES hp = {}; hp.Type = t;
    D3D12_RESOURCE_DESC d = {}; d.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER; d.Width = size; d.Height = 1; d.DepthOrArraySize = 1;
    d.MipLevels = 1; d.SampleDesc.Count = 1; d.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR; d.Flags = flags;
    ID3D12Resource *r = nullptr;
    dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, D3D12_RESOURCE_STATE_COMMON, nullptr, __uuidof(ID3D12Resource), (void **)&r);
    return r;
}

struct Block { uint16_t c0, c1; uint8_t idx[4]; };

static void rgb565(uint16_t c, float *o)
{
    o[0] = ((c >> 11) & 31) / 31.0f; o[1] = ((c >> 5) & 63) / 63.0f; o[2] = (c & 31) / 31.0f;
}

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    auto cs = read_file(dir + "/bc_cs.dxil");
    if (cs.empty()) { std::printf("FAIL: cannot read bc_cs.dxil\n"); return 1; }
    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    D3D12_DESCRIPTOR_RANGE1 ranges[2] = {
        { D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 0, 0, D3D12_DESCRIPTOR_RANGE_FLAG_NONE, 0 },
        { D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 1, 0, 0, D3D12_DESCRIPTOR_RANGE_FLAG_NONE, 1 },
    };
    D3D12_ROOT_PARAMETER1 param = {};
    param.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    param.DescriptorTable = { 2, ranges };
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd = {};
    rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    rsd.Desc_1_1 = { 1, &param, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    ID3DBlob *sig = nullptr, *err = nullptr;
    CHECK(D3D12SerializeVersionedRootSignature(&rsd, &sig, &err));
    ID3D12RootSignature *rs; CHECK(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&rs));
    D3D12_COMPUTE_PIPELINE_STATE_DESC pd = {}; pd.pRootSignature = rs; pd.CS = { cs.data(), cs.size() };
    ID3D12PipelineState *pso; CHECK(dev->CreateComputePipelineState(&pd, __uuidof(ID3D12PipelineState), (void **)&pso));

    /* Four blocks (2x2), c0 > c1 so the four-colour palette is used; each row uses all indices. */
    const Block blocks[4] = {
        { 0xF800, 0x001F, { 0xE4, 0x1B, 0x4E, 0xB1 } },
        { 0x07E0, 0x0000, { 0x1B, 0xE4, 0xB1, 0x4E } },
        { 0xFFFF, 0x001F, { 0x4E, 0xB1, 0xE4, 0x1B } },
        { 0x8410, 0x0001, { 0xB1, 0x4E, 0x1B, 0xE4 } },
    };
    D3D12_RESOURCE_DESC td = {};
    td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D; td.Width = 8; td.Height = 8; td.DepthOrArraySize = 1; td.MipLevels = 1;
    td.Format = DXGI_FORMAT_BC1_UNORM; td.SampleDesc.Count = 1;
    D3D12_HEAP_PROPERTIES dh = {}; dh.Type = D3D12_HEAP_TYPE_DEFAULT;
    ID3D12Resource *tex; CHECK(dev->CreateCommittedResource(&dh, D3D12_HEAP_FLAG_NONE, &td, D3D12_RESOURCE_STATE_COPY_DEST, nullptr, __uuidof(ID3D12Resource), (void **)&tex));
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT fp; UINT rows; UINT64 row_size, total;
    dev->GetCopyableFootprints(&td, 0, 1, 0, &fp, &rows, &row_size, &total);

    ID3D12Resource *up = buffer(dev, D3D12_HEAP_TYPE_UPLOAD, 4096);
    uint8_t *m; CHECK(up->Map(0, nullptr, (void **)&m));
    std::memset(m, 0, 4096);
    for (int by = 0; by < 2; by++)
        std::memcpy(m + by * fp.Footprint.RowPitch, &blocks[by * 2], 16);
    up->Unmap(0, nullptr);
    ID3D12Resource *out = buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 64 * 16, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    ID3D12Resource *rb = buffer(dev, D3D12_HEAP_TYPE_READBACK, 64 * 16);

    D3D12_DESCRIPTOR_HEAP_DESC hd = {}; hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV; hd.NumDescriptors = 2;
    hd.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    ID3D12DescriptorHeap *heap; CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&heap));
    UINT inc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_CPU_DESCRIPTOR_HANDLE h = heap->GetCPUDescriptorHandleForHeapStart();
    D3D12_SHADER_RESOURCE_VIEW_DESC sv = {};
    sv.Format = DXGI_FORMAT_BC1_UNORM; sv.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D;
    sv.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING; sv.Texture2D.MipLevels = 1;
    dev->CreateShaderResourceView(tex, &sv, h);
    D3D12_UNORDERED_ACCESS_VIEW_DESC uv = {};
    uv.ViewDimension = D3D12_UAV_DIMENSION_BUFFER; uv.Buffer.NumElements = 64; uv.Buffer.StructureByteStride = 16;
    dev->CreateUnorderedAccessView(out, nullptr, &uv, { h.ptr + inc });

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, pso, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    D3D12_TEXTURE_COPY_LOCATION dst = {}; dst.pResource = tex; dst.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
    D3D12_TEXTURE_COPY_LOCATION src = {}; src.pResource = up; src.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT; src.PlacedFootprint = fp;
    list->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);
    list->SetComputeRootSignature(rs);
    list->SetDescriptorHeaps(1, &heap);
    list->SetComputeRootDescriptorTable(0, heap->GetGPUDescriptorHandleForHeapStart());
    list->Dispatch(1, 1, 1);
    list->CopyBufferRegion(rb, 0, out, 0, 64 * 16);
    CHECK(list->Close());
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    queue->Signal(fence, 1);
    fence->SetEventOnCompletion(1, ev);
    if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: timeout\n"); return 1; }

    float *r; CHECK(rb->Map(0, nullptr, (void **)&r));
    UINT bad = 0;
    for (int y = 0; y < 8; y++)
        for (int x = 0; x < 8; x++) {
            const Block &b = blocks[(y / 4) * 2 + x / 4];
            float c0[3], c1[3], e[3];
            rgb565(b.c0, c0); rgb565(b.c1, c1);
            int i = (b.idx[y % 4] >> (2 * (x % 4))) & 3;
            for (int k = 0; k < 3; k++)
                e[k] = i == 0 ? c0[k] : i == 1 ? c1[k] : i == 2 ? (2 * c0[k] + c1[k]) / 3 : (c0[k] + 2 * c1[k]) / 3;
            const float *g = r + (y * 8 + x) * 4;
            bool ok = std::fabs(g[0] - e[0]) < 0.03f && std::fabs(g[1] - e[1]) < 0.03f && std::fabs(g[2] - e[2]) < 0.03f && std::fabs(g[3] - 1) < 0.01f;
            if (!ok && bad++ < 6)
                std::printf("  texel %d,%d: got %.3f %.3f %.3f %.3f, expected %.3f %.3f %.3f 1\n", x, y, g[0], g[1], g[2], g[3], e[0], e[1], e[2]);
        }
    rb->Unmap(0, nullptr);
    std::printf("bc1: %u of 64 texels wrong\n%s\n", bad, bad ? "FAIL" : "PASS");
    return bad ? 1 : 0;
}
