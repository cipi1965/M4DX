/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * P3 test: typed buffer views and UAV counters (typed_cs.dxil).
 *  - SRV Buffer<uint> (R32_UINT) starting at FirstElement 4 (16-byte aligned: Metal texture-buffer
 *    views must be, and MSC 4.0b3 ignores the padding for typed views);
 *  - UAV RWBuffer<uint> (R32_UINT);
 *  - UAV RWStructuredBuffer<uint> with a counter resource (IncrementCounter).
 * Expect out[i] = in[4 + i] * 2, counter = 256, and every thread id present in the counted buffer.
 * TYPED_OOB=1 runs typed_oob_cs.dxil instead: indices -4..-1 read 0 and write nothing, with both typed views at
 * element TYPED_FIRST.
 * TYPED_WAVE=1 runs wave_inactive_cs.dxil: WaveReadLaneAt of an inactive neighbour lane.
 * Usage: typedtest.exe <dir with typed_cs.dxil>
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdint>
#include <cstdlib>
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

int main(int argc, char **argv)
{
    std::string dir = argc > 1 ? argv[1] : ".";
    const bool oob = std::getenv("TYPED_OOB") != nullptr;
    const bool wave = std::getenv("TYPED_WAVE") != nullptr;
    auto cs = read_file(dir + (wave ? "/wave_inactive_cs.dxil" : oob ? "/typed_oob_cs.dxil" : "/typed_cs.dxil"));
    if (cs.empty()) { std::printf("FAIL: cannot read the shader\n"); return 1; }
    ID3D12Device *dev; CHECK(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device), (void **)&dev));
    D3D12_COMMAND_QUEUE_DESC qd = {}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue; CHECK(dev->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue), (void **)&queue));

    D3D12_DESCRIPTOR_RANGE1 range = { D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 0, 0, D3D12_DESCRIPTOR_RANGE_FLAG_NONE, 0 };
    D3D12_DESCRIPTOR_RANGE1 urange = { D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 2, 0, 0, D3D12_DESCRIPTOR_RANGE_FLAG_NONE, 1 };
    D3D12_DESCRIPTOR_RANGE1 ranges[2] = { range, urange };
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

    const UINT N = 256;
    /* TYPED_FIRST overrides the SRV's first element (default 4, 16-byte aligned). */
    const UINT first = std::getenv("TYPED_FIRST") ? (UINT)std::atoi(std::getenv("TYPED_FIRST")) : 4;
    ID3D12Resource *up = buffer(dev, D3D12_HEAP_TYPE_UPLOAD, 4 * 1024);
    uint32_t *m; CHECK(up->Map(0, nullptr, (void **)&m));
    for (UINT i = 0; i < N + 16; i++) m[i] = 1000 + i;
    std::memset(m + 512, 0, 16); /* counter initial value */
    up->Unmap(0, nullptr);
    ID3D12Resource *in = buffer(dev, D3D12_HEAP_TYPE_DEFAULT, (N + 16) * 4);
    ID3D12Resource *out = buffer(dev, D3D12_HEAP_TYPE_DEFAULT, (N + 16) * 4, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    ID3D12Resource *counted = buffer(dev, D3D12_HEAP_TYPE_DEFAULT, N * 4, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    ID3D12Resource *counter = buffer(dev, D3D12_HEAP_TYPE_DEFAULT, 4096, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    ID3D12Resource *rb = buffer(dev, D3D12_HEAP_TYPE_READBACK, 4096);

    D3D12_DESCRIPTOR_HEAP_DESC hd = {}; hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV; hd.NumDescriptors = 4;
    hd.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    ID3D12DescriptorHeap *heap; CHECK(dev->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap), (void **)&heap));
    UINT inc = dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_CPU_DESCRIPTOR_HANDLE h = heap->GetCPUDescriptorHandleForHeapStart();
    D3D12_SHADER_RESOURCE_VIEW_DESC sv = {};
    sv.Format = DXGI_FORMAT_R32_UINT; sv.ViewDimension = D3D12_SRV_DIMENSION_BUFFER;
    sv.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    sv.Buffer.FirstElement = first; sv.Buffer.NumElements = N;
    dev->CreateShaderResourceView(in, &sv, h);
    D3D12_UNORDERED_ACCESS_VIEW_DESC uv = {};
    uv.Format = DXGI_FORMAT_R32_UINT; uv.ViewDimension = D3D12_UAV_DIMENSION_BUFFER; uv.Buffer.NumElements = N; uv.Buffer.FirstElement = oob ? first : 0;
    dev->CreateUnorderedAccessView(out, nullptr, &uv, { h.ptr + inc });
    D3D12_UNORDERED_ACCESS_VIEW_DESC cv = {};
    cv.Format = DXGI_FORMAT_UNKNOWN; cv.ViewDimension = D3D12_UAV_DIMENSION_BUFFER; cv.Buffer.NumElements = N;
    cv.Buffer.StructureByteStride = 4; cv.Buffer.CounterOffsetInBytes = 0;
    dev->CreateUnorderedAccessView(counted, counter, &cv, { h.ptr + 2 * inc });

    ID3D12CommandAllocator *alloc; CHECK(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, __uuidof(ID3D12CommandAllocator), (void **)&alloc));
    ID3D12GraphicsCommandList *list; CHECK(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, pso, __uuidof(ID3D12GraphicsCommandList), (void **)&list));
    list->CopyBufferRegion(in, 0, up, 0, (N + 16) * 4);
    list->CopyBufferRegion(counter, 0, up, 2048, 4);
    list->SetComputeRootSignature(rs);
    list->SetDescriptorHeaps(1, &heap);
    list->SetComputeRootDescriptorTable(0, heap->GetGPUDescriptorHandleForHeapStart());
    list->Dispatch(N / 64, 1, 1);
    list->CopyBufferRegion(rb, 0, out, oob ? (first - 4) * 4 : 0, N * 4);
    list->CopyBufferRegion(rb, 1024, counted, 0, N * 4);
    list->CopyBufferRegion(rb, 2048, counter, 0, 4);
    CHECK(list->Close());
    ID3D12CommandList *lists[] = { list };
    queue->ExecuteCommandLists(1, lists);
    ID3D12Fence *fence; CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, __uuidof(ID3D12Fence), (void **)&fence));
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    queue->Signal(fence, 1);
    fence->SetEventOnCompletion(1, ev);
    if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { std::printf("FAIL: timeout\n"); return 1; }

    CHECK(rb->Map(0, nullptr, (void **)&m));
    if (wave) {
        /* m[i]: thread i's lane; m[256 + i]: 1 + the group thread id it read from the lane before, on odd inputs. */
        UINT reads = 0, own = 0, other = 0;
        for (UINT i = 0; i < N; i++) {
            if (!((1000 + first + i) & 1) || m[i] == 0) continue; /* no read, or no lane before it */
            reads++;
            if (m[256 + i] == 1 + i % 64) own++;
            else if (m[256 + i] != i % 64) other++;
        }
        std::printf("inactive neighbour: %u reads, %u returned the reader's own id, %u another value\n", reads, own, other);
        bool ok = reads && !own && !other;
        std::printf("%s\n", ok ? "PASS" : "FAIL");
        return ok ? 0 : 1;
    }
    if (oob) {
        /* m[i]: element i - 4 of the output view; m[256 + i]: what thread i read at i - 4. */
        UINT wrote = 0, read = 0, in_bounds = 0;
        for (UINT i = 0; i < 4; i++) { wrote += m[i] != 0; read += m[256 + i] != 0; }
        for (UINT i = 4; i < N; i++) in_bounds += m[i] != 7000 + i || m[256 + i] != 1000 + first + i - 4;
        std::printf("below 0: %u of 4 reads not 0, %u of 4 writes landed; in bounds: %u wrong\n", read, wrote, in_bounds);
        bool ok = !wrote && !read && !in_bounds;
        std::printf("%s\n", ok ? "PASS" : "FAIL");
        return ok ? 0 : 1;
    }
    UINT bad = 0;
    for (UINT i = 0; i < N; i++) bad += m[i] != (1000 + first + i) * 2;
    std::printf("typed: out[0] = %u (expect %u), %u of %u wrong\n", m[0], (1000 + first) * 2, bad, N);
    std::vector<int> seen(N, 0);
    for (UINT i = 0; i < N; i++) if (m[256 + i] < N) seen[m[256 + i]]++;
    UINT missing = 0;
    for (UINT i = 0; i < N; i++) missing += seen[i] != 1;
    std::printf("counter: %u (expect %u), %u thread ids missing or duplicated\n", m[512], N, missing);
    bool ok = bad == 0 && m[512] == N && missing == 0;
    rb->Unmap(0, nullptr);
    std::printf("%s\n", ok ? "PASS" : "FAIL");
    return ok ? 0 : 1;
}
